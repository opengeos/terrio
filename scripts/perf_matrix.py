# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT
"""Performance matrix: every way a format's files and reads vary, measured in one run, against GDAL.

A perf pull request for each newly noticed case does not scale. For each format, this script lists
the axes its files vary along (codec, filter, type, chunking, layout) and the ways they are read
(one window, many windows, the whole file, an overview, several threads; a bbox or a few
columns), builds a fixture for each relevant file combination with GDAL or zarr-python, and reads
each fixture every way from a local path and over HTTP with a simulated round-trip time. terrio
and GDAL each read in a fresh process. A case records time, and what the read cost against what it
needed: bytes read or transferred against the bytes of the chunks the read touches, HTTP requests,
sequential rounds of requests and peak memory. The report ranks the worst cases and groups the
time ratios by axis, so a round of optimization starts from the slow areas, not from one file.

    python scripts/perf_matrix.py fixtures --format geotiff        # once: ~0.9 GB
    python scripts/perf_matrix.py run --format geotiff             # every case, 3 samples
    python scripts/perf_matrix.py run --format zarr --only v3_zstd --access window --quick
    python scripts/perf_matrix.py report RESULTS.jsonl             # the summary of a run again
    python scripts/perf_matrix.py run --format zarr --base /tmp/terrio-main   # also time another build
    python scripts/perf_matrix.py counts --out /tmp/counts --base /tmp/terrio-main  # exact I/O counts
    python scripts/perf_matrix.py run --format zarr --js           # also terrio-js and terrio-js/zarr, and zarrita, in Node.js

`--base DIR` times a second terrio build (`pip install --target DIR` of its wheel) in the same
run, interleaved with this one and GDAL: the report then gives this build's time against the base.
`--rust PROGRAM` times the same reads through terrio's Rust API, without Python (geotiff, zarr,
geoparquet and warped-vrt; PROGRAM: `cargo build --release -p terrio --example perf_matrix_reader`).

Formats: geotiff, zarr, geoparquet, flatgeobuf, geopackage, shapefile, geojson, geojsonseq, csv,
geopackage-tiles (GeoPackage tile pyramids, PNG and WebP files), grib, netcdf, hdf5 (a variable
of a netCDF-4 file read as HDF5), jpeg2000, warped-vrt (a warped VRT of a mosaic VRT of a GeoTIFF,
read as rows of small tiles by 1 to 8 threads, a handle each); xarray-reproject (a NumPy or dask
DataArray reprojected by terrio, rioxarray and odc-geo); stac-cube (a time series of remote COGs
read as one cube with `open_stac` and dask, over HTTP); geotiff-write, zarr-write,
geoparquet-write, flatgeobuf-write and geopackage-write: writes of the GeoTIFF and GeoParquet
fixtures, each compared with GDAL's output; zarr-convert: Zarr stores converted to stores of other
chunks, compared the same way; the operations
warp and terrain, which run on a GeoTIFF fixture and compare their output with GDAL's pixel by
pixel; rasterize, of the FlatGeobuf fixtures, compared pixel by pixel; zonal, statistics of a
GeoTIFF fixture per polygon, compared zone by zone; vectorize (polygonize and contour), compared feature by feature;
vector-ops (reproject, simplify, clip and buffer of the FlatGeobuf fixtures), compared by feature id;
cli and cli-vector: terrio's commands against GDAL's programs, each a process, outputs compared
(--terrio-bin: terrio's command-line binary too);
mcp and mcp-vector: the same commands as tool calls to terrio's MCP server. Needs terrio's Python module (a release
build: `maturin develop --release` in python/), GDAL's Python bindings (with its GRIB and
JP2OpenJPEG drivers for grib, netCDF and HDF5 drivers for netcdf and hdf5, JP2OpenJPEG for jpeg2000), pyogrio and PyArrow
(the vector formats) and zarr-python 3 (Zarr fixtures) in one environment.
Fixtures and results stay in --dir, out of the repository. docs/benchmarks.md describes the method.

`--source s3` of geotiff-write and zarr-write sends the outputs to the harness's S3 server (PUT and multipart
uploads) and counts the requests and bytes of those uploads, against GDAL's `/vsis3/`.

geotiff-real and geoparquet-real read public files, downloaded once and pinned by size and
SHA-256, as the fixtures of their format are read; `--source s3-public` reads the two that are
objects of public AWS buckets from AWS S3 itself, unsigned. osm reads two OpenStreetMap PBF
extracts, pinned likewise, layer by layer. geotiff-large is a GeoTIFF larger than a worker
capped with --memory-max (Linux, systemd-run --user), read in windows and decimated, and copied
whole (translate, local and cold only), terrio's copy compared with GDAL's reference copy.
zarr-large is a Zarr array of the same size, read in windows and copied whole likewise, and
geoparquet-large a GeoParquet file of polygons larger than the cap, read in bboxes and filtered.
"""

from __future__ import annotations

import argparse
import bisect
import contextlib
import errno
import functools
import importlib.metadata
import itertools
import json
import math
import os
import re
import resource
import shutil
import signal
import statistics
import struct
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
import uuid
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

WIN = 512  # side of a raster window, in pixels


def windows(size: int, n: int) -> list[tuple[int, int, int, int]]:
    """The n windows of WIN pixels, off the chunk grid, spread over the raster (deterministic).

    Args:
        size: The raster's side, in pixels.
        n: The number of windows.

    Returns:
        `(x, y, width, height)` of each window.
    """
    step = (size - WIN) / max(1, n - 1)
    return [
        (int(100 + i * step * 0.97) % (size - WIN), int(37 + ((i * 7) % n) * step * 0.97) % (size - WIN), WIN, WIN)
        for i in range(n)
    ]


def single_blas_threads(env) -> dict:
    """A copy of `env` with NumPy's BLAS and OpenMP pools at one thread, a user's own values kept.

    conda-forge's NumPy (OpenBLAS) starts one thread per CPU on import, and they spin for the next
    ~100 ms. A worker's first read comes right after its imports, and on a loaded machine its
    threads compete with them: a 4-thread terrio window read of a Zarr store took 5 to 13 ms
    instead of 1.5 to 2, and GDAL's reads slowed too (docs/benchmarks.md, "the environment").

    Args:
        env: The environment (a mapping).

    Returns:
        A dict of `env` with `OMP_NUM_THREADS` and `OPENBLAS_NUM_THREADS` set to 1 where unset or
        empty. Only OpenMP and OpenBLAS are pinned, not MKL or Accelerate.
    """
    return {**env, **{k: env.get(k) or "1" for k in ("OMP_NUM_THREADS", "OPENBLAS_NUM_THREADS")}}


def terrain(np, size: int, bands: int, dtype: str):
    """Smooth terrain plus noise, per band, that compresses like real imagery or a DEM.

    8-bit bands are noisier, so JPEG/WebP tiles have real sizes.

    Args:
        np: The numpy module.
        size: The side of each band, in pixels.
        bands: The number of bands.
        dtype: The numpy data type's name.

    Returns:
        An array of shape `(bands, size, size)`.
    """
    y, x = np.mgrid[0:size, 0:size].astype("float32") / size
    rng = np.random.default_rng(1)
    out = np.empty((bands, size, size), dtype)
    for b in range(bands):
        z = np.sin(6 * x + b) * np.cos(5 * y) + 0.3 * np.sin(40 * x * y + b)
        z += (0.15 if dtype == "uint8" else 0.02) * rng.standard_normal(z.shape, dtype="float32")
        if dtype == "uint8":
            z = np.clip((z + 1.5) * 80, 0, 255)
        elif dtype in ("uint16", "int16"):
            z = (z + 1.5) * 8000 - (12000 if dtype == "int16" else 0)
        else:
            z = z * 1000 + 500
        out[b] = z
    return out


def checksum(a) -> tuple[float, int]:
    """The sum and count of a read's values, summed in float64 without a float64 copy.

    Args:
        a: The values read (an array, or anything numpy takes as one).

    Returns:
        `(sum, count)`.
    """
    import numpy as np

    a = np.asarray(a)
    return float(a.sum(dtype="float64")), int(a.size)


def _arrow_canonical(t):
    """An Arrow type with the widest integer, float, string and binary types and nullable fields.

    Args:
        t: The type, with any extension type unwrapped.

    Returns:
        The type every tool's column of the same values casts to.
    """
    import pyarrow as pa

    if pa.types.is_integer(t):
        return pa.uint64() if t == pa.uint64() else pa.int64()  # uint64 past 2**63 does not fit int64
    if pa.types.is_floating(t):
        return pa.float64()
    if pa.types.is_string(t) or pa.types.is_large_string(t):
        return pa.large_string()
    if pa.types.is_binary(t) or pa.types.is_large_binary(t):
        return pa.large_binary()
    if pa.types.is_list(t) or pa.types.is_large_list(t) or pa.types.is_fixed_size_list(t):
        return pa.large_list(_arrow_canonical(t.value_type))
    if pa.types.is_struct(t):
        return pa.struct([pa.field(f.name, _arrow_canonical(f.type)) for f in t])
    return t


def digest(results) -> str:
    """A hash of every value a case read, in order, to compare two tools' reads exactly.

    A raster's hash covers its data type, its shape without leading 1s (a band read as `(1, h, w)`
    and as `(h, w)` hash the same) and its bytes in C order. A table's covers its columns by name,
    each cast to a canonical type (`int32` and `int64` columns of the same values hash the same, as
    do chunked and sliced copies; `uint64` stays apart, so its values past 2**63 hash) and
    serialized as Arrow IPC; top-level extension columns hash as their storage. Nested extension types and dictionary-encoded columns hash as they come, so equal
    values in different encodings only fall back to the sum and count. Read metadata (the
    `metadata` of a `(metadata, table)`, such as the CRS) is not hashed: only values are compared.

    Args:
        results: What each of a case's items returned: arrays, tables or `(metadata, table)`.

    Returns:
        The hex BLAKE2b digest.
    """
    import hashlib

    import numpy as np

    h = hashlib.blake2b(digest_size=16)
    for res in results:
        table = res[1] if isinstance(res, tuple) else res
        if hasattr(table, "column_names"):
            import pyarrow as pa

            names = sorted(table.column_names)
            cols = []
            for name in names:
                col = table.column(name)
                if isinstance(col.type, pa.BaseExtensionType):
                    col = pa.chunked_array([c.storage for c in col.chunks], col.type.storage_type)
                cols.append(col.cast(_arrow_canonical(col.type)).combine_chunks())
            batch = pa.RecordBatch.from_arrays(cols, names=names)
            # A serialized batch holds no schema: the names and canonical types are hashed apart.
            h.update(batch.schema.serialize())
            h.update(batch.serialize())
        else:
            a = np.ascontiguousarray(res)
            shape = a.shape
            while len(shape) > 2 and shape[0] == 1:  # a band's (1, h, w) hashes as (h, w)
                shape = shape[1:]
            h.update(repr((a.dtype.str, shape)).encode())
            h.update(memoryview(a).cast("B"))
    return h.hexdigest()


def gdal_read_arrow(path: str, **kw):
    """`pyogrio.read_arrow`'s table, its geometry column named `geometry` as terrio names it.

    The digest compares columns by name, and GDAL names the geometry column as the file does
    (`geom` in a GeoPackage) or, unnamed, pyogrio's `wkb_geometry` (FlatGeobuf); the rename copies
    nothing.

    Args:
        path: The dataset's path.
        **kw: `read_arrow`'s options.

    Returns:
        The table.
    """
    import pyogrio

    info, table = pyogrio.read_arrow(path, **kw)
    geometry = info.get("geometry_name") or "wkb_geometry"  # pyogrio's name for an unnamed column
    return table.rename_columns(["geometry" if c == geometry else c for c in table.column_names])


def table_checksum(res) -> tuple[float, int]:
    """The sum and row count of a vector read: of `id`, or of `value` when `id` is not read.

    Args:
        res: A PyArrow table, or pyogrio's `(meta, table)`.

    Returns:
        `(sum, count)`.
    """
    table = res[1] if isinstance(res, tuple) else res
    col = "id" if "id" in table.column_names else "value"
    return float(table.column(col).to_numpy().sum(dtype="float64")), table.num_rows


@contextlib.contextmanager
def staged_fixture(path: Path):
    """Stage one fixture independently and preserve an already completed publisher.

    Args:
        path: Final fixture path.

    Yields:
        Path: Unique staging path with the final format suffix.
    """
    with tempfile.TemporaryDirectory(prefix=f".{path.stem}-", dir=path.parent) as directory:
        staged = Path(directory) / path.name
        yield staged
        if staged.is_dir():
            try:
                staged.rename(path)
            except OSError as exc:
                if exc.errno not in (errno.EEXIST, errno.ENOTEMPTY) or not path.is_dir():
                    raise
        else:
            try:
                os.link(staged, path)
            except FileExistsError:
                pass


def publish(path: Path, write) -> None:
    """Publish a completed fixture without sharing another writer's staging files.

    Args:
        path: Final fixture path.
        write: Callable writing a fixture to its staging path.
    """
    if path.exists():
        return
    with staged_fixture(path) as staged:
        write(staged)


# =============================================================================================
# GeoTIFF


class GeoTiff:
    """GeoTIFF fixtures (COG and stripped, by codec, type and layout) and their reads."""

    # name: (dtype, bands, size, compress, predictor, layout, interleave, block)
    FIXTURES = {
        "u8_none": ("uint8", 1, 4096, "NONE", 1, "cog", "BAND", 512),
        "u8_rgb_jpeg": ("uint8", 3, 4096, "JPEG", 1, "cog", "PIXEL", 512),
        "u8_rgb_webp": ("uint8", 3, 4096, "WEBP", 1, "cog", "PIXEL", 512),
        "u8_rgb_deflate_band": ("uint8", 3, 4096, "DEFLATE", 2, "cog", "BAND", 512),
        "u16_deflate_p2": ("uint16", 1, 4096, "DEFLATE", 2, "cog", "BAND", 512),
        "u16_lzw_p2_t256": ("uint16", 1, 4096, "LZW", 2, "cog", "BAND", 256),
        "u16_zstd_p2": ("uint16", 1, 4096, "ZSTD", 2, "cog", "BAND", 512),
        "u16_12b_deflate_pixel": ("uint16", 12, 2048, "DEFLATE", 2, "cog", "PIXEL", 256),
        "u16_12b_zstd_band": ("uint16", 12, 2048, "ZSTD", 2, "cog", "BAND", 256),
        "u16_deflate_strip": ("uint16", 1, 4096, "DEFLATE", 2, "strip", "BAND", 0),
        "i16_lzw_strip": ("int16", 1, 4096, "LZW", 2, "strip", "BAND", 0),
        "f32_none": ("float32", 1, 4096, "NONE", 1, "cog", "BAND", 512),
        "f32_deflate_p3": ("float32", 1, 4096, "DEFLATE", 3, "cog", "BAND", 512),
        "f32_lzw_p3": ("float32", 1, 4096, "LZW", 3, "cog", "BAND", 512),
        "f32_zstd_p3": ("float32", 1, 4096, "ZSTD", 3, "cog", "BAND", 512),
        "f32_lerc_zstd": ("float32", 1, 4096, "LERC_ZSTD", 1, "cog", "BAND", 512),
        "f64_deflate_p3": ("float64", 1, 4096, "DEFLATE", 3, "cog", "BAND", 512),
    }
    # One window off the tile grid, 16 scattered windows through one handle, the whole raster, the
    # whole raster decimated 8x (an overview), N threads sharing the 16 windows (`THREAD_COUNTS`).
    ACCESS = ["window", "windows16", "full", "overview", "threads4"]
    EXT = ".tif"

    @staticmethod
    def axes(name: str) -> dict:
        """The values of the matrix's axes for a fixture.

        Args:
            name: The fixture's name.

        Returns:
            Its `codec`, `dtype` and `layout`.
        """
        dtype, bands, _, compress, pred, layout, interleave, _ = GeoTiff.FIXTURES[name]
        return {
            "codec": compress + (f"+p{pred}" if pred > 1 else ""),
            "dtype": dtype,
            "layout": f"{layout}/{interleave.lower()}/{bands}b",
        }

    @staticmethod
    def make(out: Path) -> None:
        """Writes the format's fixtures that are not there yet, and its warm-up file.

        Args:
            out: The directory of the format's fixtures.
        """
        import numpy as np
        from osgeo import gdal

        gdal.UseExceptions()
        warm = gdal.GetDriverByName("MEM").Create("", 256, 256, 1)
        warm.SetGeoTransform((0, 1, 0, 0, 0, -1))
        publish(out / "_warmup.tif", lambda tmp: gdal.Translate(str(tmp), warm, format="GTiff", creationOptions=["COMPRESS=DEFLATE", "TILED=YES"]))
        types = {"uint8": "Byte", "uint16": "UInt16", "int16": "Int16", "float32": "Float32", "float64": "Float64"}
        for name, (dtype, bands, size, compress, pred, layout, interleave, block) in GeoTiff.FIXTURES.items():
            path = out / f"{name}.tif"
            if path.exists():
                continue
            mem = gdal.GetDriverByName("MEM").Create("", size, size, bands, gdal.GetDataTypeByName(types[dtype]))
            mem.SetGeoTransform((500000, 10, 0, 5000000, 0, -10))
            mem.SetProjection("EPSG:32631")
            for b, v in enumerate(terrain(np, size, bands, dtype)):
                mem.GetRasterBand(b + 1).WriteArray(v)
            opts = [f"COMPRESS={compress}", f"INTERLEAVE={interleave}"] + ([f"PREDICTOR={pred}"] if pred > 1 else [])
            if layout == "cog":
                opts += [f"BLOCKSIZE={block}", "OVERVIEW_RESAMPLING=AVERAGE"]
            driver = "COG" if layout == "cog" else "GTiff"
            publish(path, lambda tmp: gdal.Translate(str(tmp), mem, format=driver, creationOptions=opts))
            print(f"{path.name}: {path.stat().st_size >> 20} MB", flush=True)

    @staticmethod
    def meta(path: Path, access: str) -> dict | None:
        """What a read of a fixture needs, from the fixture's own chunk tables.

        Args:
            path: The fixture.
            access: The access pattern.

        Returns:
            `need_bytes` (and what the reader needs), or `None` when the access does not apply.
        """
        from osgeo import gdal

        gdal.UseExceptions()
        ds = gdal.Open(str(path))
        # The windows lie in the square of the shorter side; whole and decimated reads cover the raster.
        xsize, ysize = ds.RasterXSize, ds.RasterYSize
        size = min(xsize, ysize)
        if access == "overview" and ds.GetRasterBand(1).GetOverviewCount() == 0:
            return None
        level = None
        if access == "overview":  # the overview GDAL reads a decimation by 8 from
            level = min(range(ds.GetRasterBand(1).GetOverviewCount()), key=lambda i: abs(ds.GetRasterBand(1).GetOverview(i).XSize - xsize // 8))
        wins = {"window": windows(size, 1), "windows16": windows(size, 16), "threads4": windows(size, 16)}.get(access, [(0, 0, xsize, ysize)])
        # The bytes of the chunks the read touches, each counted once, from the TIFF block tables.
        need, seen = 0, set()
        for b in range(1, ds.RasterCount + 1):
            band = ds.GetRasterBand(b) if level is None else ds.GetRasterBand(b).GetOverview(level)
            if access == "masks":  # geotiff-real's: a mask band's blocks, a nodata mask's pixels, or none
                if band.GetMaskFlags() & gdal.GMF_ALL_VALID:
                    continue
                if (band.GetMaskFlags() & (gdal.GMF_PER_DATASET | gdal.GMF_NODATA)) == gdal.GMF_PER_DATASET:  # a mask band
                    band = band.GetMaskBand()
            bw, bh = band.GetBlockSize()
            fx, fy = xsize / band.XSize, ysize / band.YSize
            for x, y, w, h in wins:
                x, y, w, h = int(x / fx), int(y / fy), math.ceil(w / fx), math.ceil(h / fy)
                for by in range(y // bh, (y + h - 1) // bh + 1):
                    for bx in range(x // bw, (x + w - 1) // bw + 1):
                        off = band.GetMetadataItem(f"BLOCK_OFFSET_{bx}_{by}", "TIFF")
                        if off is not None and off not in seen:
                            seen.add(off)
                            need += int(band.GetMetadataItem(f"BLOCK_SIZE_{bx}_{by}", "TIFF") or 0)
        return {"size": size, "xsize": xsize, "ysize": ysize, "need_bytes": need}

    @staticmethod
    def reader(tool: str, access: str, meta: dict):
        """How a tool reads a fixture in an access pattern.

        Args:
            tool: `terrio` or `gdal`.
            access: The access pattern.
            meta: What `meta` returned for the fixture.

        Returns:
            `(open, items, check, warm)`: `open(path)` opens the source, each item reads one part of
            it, `check` turns an item's result into `(sum, count)` after the timed read, and `warm` is the
            open and read of the warm-up file.
        """
        size = meta["size"]
        xsize, ysize = meta["xsize"], meta["ysize"]
        if tool == "terrio":
            import terrio.rio as rio
            from terrio.rio.windows import Window

            def open_(p):
                return rio.open(p)

            def win(ds, w):
                return ds.read(window=Window(*w))

            def whole(ds):
                return ds.read()

            def decimated(ds):
                return ds.read(out_shape=(ds.count, ysize // 8, xsize // 8))
        else:
            from osgeo import gdal

            gdal.UseExceptions()

            def open_(p):
                return gdal.Open(_vsi(p))

            def win(ds, w):
                return ds.ReadAsArray(*w)

            def whole(ds):
                return ds.ReadAsArray()

            def decimated(ds):
                return ds.ReadAsArray(buf_xsize=xsize // 8, buf_ysize=ysize // 8)

        n = {"window": 1, "windows16": 16, "threads4": 16}.get(access)
        if n:
            items = [lambda ds, w=w: win(ds, w) for w in windows(size, n)]
        else:
            items = [whole if access == "full" else decimated]
        warm = (open_, lambda ds: win(ds, (0, 0, 64, 64)))
        return open_, items, checksum, warm


# =============================================================================================
# Zarr


class Zarr:
    """Zarr v2 and v3 fixtures (by codec, type, chunking and sharding) and their reads."""

    # name: (zarr_format, dtype, bands, size, chunk, shard, compressor)
    # compressor: none, zlib, gzip, zstd, blosc-<cname>-<shuffle>
    FIXTURES = {
        "v2_zlib_c512": (2, "float32", 1, 4096, 512, None, "zlib"),
        "v2_blosc_lz4_shuffle": (2, "float32", 1, 4096, 512, None, "blosc-lz4-shuffle"),
        "v2_blosc_zstd_bitshuffle": (2, "float32", 1, 4096, 512, None, "blosc-zstd-bitshuffle"),
        "v2_none_c512": (2, "float32", 1, 4096, 512, None, "none"),
        "v3_zstd_c256": (3, "float32", 1, 4096, 256, None, "zstd"),
        "v3_zstd_c512": (3, "float32", 1, 4096, 512, None, "zstd"),
        "v3_zstd_c1024": (3, "float32", 1, 4096, 1024, None, "zstd"),
        "v3_gzip_c512": (3, "float32", 1, 4096, 512, None, "gzip"),
        "v3_blosc_lz4_shuffle": (3, "float32", 1, 4096, 512, None, "blosc-lz4-shuffle"),
        "v3_zstd_u16": (3, "uint16", 1, 4096, 512, None, "zstd"),
        "v3_zstd_u8": (3, "uint8", 1, 4096, 512, None, "zstd"),
        "v3_zstd_f64": (3, "float64", 1, 4096, 512, None, "zstd"),
        "v3_shard2048_c256": (3, "float32", 1, 4096, 256, 2048, "zstd"),
        "v3_shard1024_c128": (3, "float32", 1, 4096, 128, 1024, "zstd"),
        # Cubes: 12 bands chunked one band per chunk, or all bands in each chunk.
        "v3_cube12_band_chunks": (3, "uint16", 12, 2048, (1, 512, 512), None, "zstd"),
        "v3_cube12_all_bands": (3, "uint16", 12, 2048, (12, 256, 256), None, "zstd"),
    }
    # As GeoTIFF's, with `band` (one band of a cube) in place of an overview.
    ACCESS = ["window", "windows16", "full", "band", "threads4"]
    EXT = ".zarr"
    TILE = None  # the side of the terrain repeated over the array: None, the array's own side

    @classmethod
    def axes(cls, name: str) -> dict:
        """The values of the matrix's axes for a fixture.

        Args:
            name: The fixture's name.

        Returns:
            Its `codec`, `dtype` and `layout`.
        """
        fmt, dtype, bands, _, chunk, shard, comp = cls.FIXTURES[name]
        side = chunk if isinstance(chunk, int) else "x".join(map(str, chunk))
        return {
            "codec": f"v{fmt}/{comp}",
            "dtype": dtype,
            "layout": f"{'shard ' + str(shard) + '/' if shard else ''}chunk {side}/{bands}b",
        }

    @staticmethod
    def _codecs(fmt: int, comp: str):
        """The zarr-python compressor of a fixture.

        Args:
            fmt: The Zarr format, 2 or 3.
            comp: `none`, `zlib`, `gzip`, `zstd` or `blosc-<cname>-<shuffle>`.

        Returns:
            The codec, or `None` for `none`.
        """
        from zarr.codecs import BloscCodec, GzipCodec, ZstdCodec

        if comp == "none":
            return None
        if fmt == 2:
            import numcodecs

            if comp.startswith("blosc"):
                _, cname, shuffle = comp.split("-")
                return numcodecs.Blosc(cname=cname, clevel=5, shuffle={"shuffle": 1, "bitshuffle": 2}[shuffle])
            return {"zlib": numcodecs.Zlib(level=6), "gzip": numcodecs.GZip(level=6), "zstd": numcodecs.Zstd(level=3)}[comp]
        if comp.startswith("blosc"):
            _, cname, shuffle = comp.split("-")
            return BloscCodec(cname=cname, clevel=5, shuffle=shuffle)
        return {"gzip": GzipCodec(level=6), "zstd": ZstdCodec(level=3)}[comp]

    @classmethod
    def make(cls, out: Path) -> None:
        """Writes the format's fixtures that are not there yet, and its warm-up file.

        Args:
            out: The directory of the format's fixtures.
        """
        import numpy as np
        import zarr

        def warmup(path):
            """Write the tiny initialization fixture.

            Args:
                path: Isolated staging directory.
            """
            w = zarr.create_array(str(path), shape=(256, 256), chunks=(256, 256), dtype="uint8", zarr_format=3, overwrite=True)
            w[:] = 1

        publish(out / "_warmup.zarr", warmup)
        for name, (fmt, dtype, bands, size, chunk, shard, comp) in cls.FIXTURES.items():
            path = out / f"{name}.zarr"
            if path.exists():
                continue
            tile = cls.TILE or size
            if size % tile:
                raise ValueError(f"{name}: its side, {size}, is not a multiple of the terrain's, {tile}")
            data = terrain(np, tile, bands, dtype)
            if bands == 1:
                data = data[0]
            chunks = (chunk, chunk) if isinstance(chunk, int) else chunk
            shards = (shard, shard) if shard else None

            def write(tmp, data=data, size=size, tile=tile, chunks=chunks, shards=shards, fmt=fmt, dtype=dtype, comp=comp, bands=bands):
                z = zarr.create_array(
                    str(tmp), shape=(*data.shape[:-2], size, size), chunks=chunks, shards=shards, dtype=dtype, zarr_format=fmt,
                    compressors=Zarr._codecs(fmt, comp), fill_value=0,
                    dimension_names=None if fmt == 2 else (["band", "y", "x"] if bands > 1 else ["y", "x"]),
                )
                for y in range(0, size, tile):
                    for x in range(0, size, tile):
                        z[..., y:y + tile, x:x + tile] = data

            publish(path, write)
            mb = sum(f.stat().st_size for f in path.rglob("*") if f.is_file()) >> 20
            print(f"{path.name}: {mb} MB", flush=True)

    @classmethod
    def meta(cls, path: Path, access: str) -> dict | None:
        """What a read of a fixture needs, from the fixture's own chunk tables.

        Args:
            path: The fixture.
            access: The access pattern.

        Returns:
            `need_bytes` (and what the reader needs), or `None` when the access does not apply.
        """
        fmt, dtype, bands, size, chunk, shard, _ = cls.FIXTURES[path.stem]
        if access == "band" and bands == 1:
            return None
        cb, ch = (1, chunk) if isinstance(chunk, int) else (chunk[0], chunk[1])
        wins = {"window": windows(size, 1), "windows16": windows(size, 16), "threads4": windows(size, 16)}.get(access, [(0, 0, size, size)])
        band_sel = [5] if access == "band" else range(bands)
        need, seen = 0, set()

        def key(b, cy, cx):
            idx = ([b] if bands > 1 else []) + [cy, cx]
            return ".".join(map(str, idx)) if fmt == 2 else "c/" + "/".join(map(str, idx))

        for b in sorted({b // cb for b in band_sel}):
            for x, y, w, h in wins:
                for cy in range(y // ch, (y + h - 1) // ch + 1):
                    for cx in range(x // ch, (x + w - 1) // ch + 1):
                        if (b, cy, cx) in seen:
                            continue
                        seen.add((b, cy, cx))
                        if not shard:
                            f = path / key(b, cy, cx)
                            need += f.stat().st_size if f.exists() else 0
                            continue
                        # Sharded: the inner chunk's bytes, from the shard's index at its end:
                        # (offset, nbytes) little-endian uint64 pairs, then a CRC32C.
                        per = shard // ch
                        f = path / key(b, cy // per, cx // per)
                        n = per * per
                        with open(f, "rb") as fh:
                            fh.seek(-(16 * n + 4), 2)
                            index = struct.unpack(f"<{2 * n}Q", fh.read(16 * n))
                        i = (cy % per) * per + cx % per
                        need += index[2 * i + 1] if index[2 * i] != 2**64 - 1 else 0
                        if ("index", f) not in seen:
                            seen.add(("index", f))
                            need += 16 * n + 4
        return {"size": size, "bands": bands, "need_bytes": need}

    @staticmethod
    def reader(tool: str, access: str, meta: dict):
        """How a tool reads a fixture in an access pattern.

        Args:
            tool: `terrio` or `gdal`.
            access: The access pattern.
            meta: What `meta` returned for the fixture.

        Returns:
            `(open, items, check, warm)`: `open(path)` opens the source, each item reads one part of
            it, `check` turns an item's result into `(sum, count)` after the timed read, and `warm` is the
            open and read of the warm-up file.
        """
        size = meta["size"]
        if tool == "terrio":
            import terrio

            def open_(p):
                return terrio.open_raster(p, lazy=True)

            def win(ds, w):
                return ds.read(window=w)

            def whole(ds):
                return ds.read()

            def band(ds):
                return ds.read(6)
        else:
            from osgeo import gdal

            gdal.UseExceptions()

            def open_(p):
                return gdal.Open(p if p.startswith("/") else f'ZARR:"{_vsi(p)}"')

            def win(ds, w):
                return ds.ReadAsArray(*w)

            def whole(ds):
                return ds.ReadAsArray()

            def band(ds):
                return ds.GetRasterBand(6).ReadAsArray()

        n = {"window": 1, "windows16": 16, "threads4": 16}.get(access)
        if n:
            items = [lambda ds, w=w: win(ds, w) for w in windows(size, n)]
        else:
            items = [whole if access == "full" else band]
        warm = (open_, lambda ds: win(ds, (0, 0, 64, 64)))
        return open_, items, checksum, warm


# =============================================================================================
# GeoParquet


class GeoParquet:
    """GeoParquet fixtures (by geometry, encoding, compression and row groups) and their reads."""

    # name: (geometry, rows, row_group, compression, encoding, covering bbox, sorted by bbox)
    FIXTURES = {
        "poly_wkb_rg64k_zstd_bbox_sorted": ("polygon", 400_000, 65536, "ZSTD", "WKB", True, True),
        "poly_wkb_rg64k_zstd_bbox_unsorted": ("polygon", 400_000, 65536, "ZSTD", "WKB", True, False),
        "poly_wkb_rg64k_zstd_nobbox_sorted": ("polygon", 400_000, 65536, "ZSTD", "WKB", False, True),
        "poly_wkb_rg64k_snappy_bbox_sorted": ("polygon", 400_000, 65536, "SNAPPY", "WKB", True, True),
        "poly_wkb_rg8k_zstd_bbox_sorted": ("polygon", 400_000, 8192, "ZSTD", "WKB", True, True),
        "poly_wkb_rg1m_zstd_bbox_sorted": ("polygon", 400_000, 1_000_000, "ZSTD", "WKB", True, True),
        "poly_geoarrow_rg64k_zstd_sorted": ("polygon", 400_000, 65536, "ZSTD", "GEOARROW", False, True),
        "point_wkb_rg64k_zstd_bbox_sorted": ("point", 2_000_000, 65536, "ZSTD", "WKB", True, True),
        "point_geoarrow_rg64k_zstd_sorted": ("point", 2_000_000, 65536, "ZSTD", "GEOARROW", False, True),
        "line_wkb_rg64k_zstd_bbox_sorted": ("line", 400_000, 65536, "ZSTD", "WKB", True, True),
    }
    # Every column; the geometry and two attributes; a bbox of 1% of the extent; 16 such bboxes
    # through one handle (a reader of tiles); N threads sharing the 16 (`THREAD_COUNTS`); an attribute
    # filter `id < 4000`: 1% of polygons and lines, 0.2% of points.
    ACCESS = ["full", "columns", "bbox", "bbox16", "threads4", "where"]
    EXT = ".parquet"
    EXTENT = (0.0, 0.0, 100_000.0, 100_000.0)
    BOX = 10  # a bbox's side: 1/BOX of the extent's

    @staticmethod
    def axes(name: str) -> dict:
        """The values of the matrix's axes for a fixture.

        Args:
            name: The fixture's name.

        Returns:
            Its `codec`, `dtype` and `layout`.
        """
        geom, _, rg, comp, enc, cover, sort = GeoParquet.FIXTURES[name]
        return {
            "codec": f"{enc}/{comp}",
            "dtype": geom,
            "layout": f"rg {rg}/{'bbox' if cover else 'no bbox'}/{'sorted' if sort else 'unsorted'}",
        }

    @staticmethod
    def sources(out: Path) -> dict[str, Path]:
        """Writes the FlatGeobuf files the vector fixtures are translated from, if not there yet.

        Clustered features (parcels or buildings around 200 towns) with `id`, `value`, `class` and
        `year`, in `id` order, as many of each geometry as GeoParquet's largest fixture of it has.

        Args:
            out: The directory of the format's fixtures.

        Returns:
            The file of each geometry: `polygon`, `point` and `line`.
        """
        import numpy as np
        from osgeo import gdal, ogr, osr

        gdal.UseExceptions()
        x0, y0, x1, y1 = GeoParquet.EXTENT
        srs = osr.SpatialReference()
        srs.ImportFromEPSG(32631)
        sources = {}
        for geom in ("polygon", "point", "line"):
            n = max(r for g, r, *_ in GeoParquet.FIXTURES.values() if g == geom)
            src = out / f"_src_{geom}.fgb"
            sources[geom] = src
            if src.exists():
                continue
            with staged_fixture(src) as staged:
                rng = np.random.default_rng(2)
                # Clustered, like parcels or buildings: centres drawn around 200 towns.
                towns = rng.uniform((x0, y0), (x1, y1), (200, 2))
                c = towns[rng.integers(0, 200, n)] + rng.normal(0, 2500, (n, 2))
                c = np.clip(c, (x0, y0), (x1, y1))
                ds = ogr.GetDriverByName("FlatGeobuf").CreateDataSource(str(staged))
                try:
                    kind = {"polygon": ogr.wkbPolygon, "point": ogr.wkbPoint, "line": ogr.wkbLineString}[geom]
                    lyr = ds.CreateLayer("data", srs, kind, ["SPATIAL_INDEX=NO"])
                    for fname, ftype in (("id", ogr.OFTInteger64), ("value", ogr.OFTReal), ("class", ogr.OFTString), ("year", ogr.OFTInteger)):
                        lyr.CreateField(ogr.FieldDefn(fname, ftype))
                    defn = lyr.GetLayerDefn()
                    classes = ["shrubland", "grassland", "forest", "urban", "water", "wetland", "bare"]
                    values, years, cls = rng.gamma(2, 50, n), rng.integers(2000, 2026, n), rng.integers(0, 7, n)
                    nv = rng.integers(5, 24, n)
                    radius = rng.uniform(10, 80, n)
                    lyr.StartTransaction()
                    for i in range(n):
                        f = ogr.Feature(defn)
                        f["id"], f["value"], f["class"], f["year"] = i, float(values[i]), classes[cls[i]], int(years[i])
                        cx, cy = c[i]
                        if geom == "point":
                            g = ogr.CreateGeometryFromWkt(f"POINT ({cx:.2f} {cy:.2f})")
                        else:
                            a = np.sort(rng.uniform(0, 2 * np.pi, nv[i]))
                            r = radius[i] * rng.uniform(0.6, 1.0, nv[i])
                            xs, ys = cx + r * np.cos(a), cy + r * np.sin(a)
                            pts = ", ".join(f"{x:.2f} {y:.2f}" for x, y in zip(xs, ys, strict=True))
                            if geom == "polygon":
                                g = ogr.CreateGeometryFromWkt(f"POLYGON (({pts}, {xs[0]:.2f} {ys[0]:.2f}))")
                            else:
                                g = ogr.CreateGeometryFromWkt(f"LINESTRING ({pts})")
                        f.SetGeometry(g)
                        lyr.CreateFeature(f)
                    lyr.CommitTransaction()
                finally:
                    lyr = None
                    ds = None
        return sources

    @staticmethod
    def make(out: Path) -> None:
        """Writes the format's fixtures that are not there yet, and its warm-up file.

        Args:
            out: The directory of the format's fixtures.
        """
        from osgeo import gdal

        gdal.UseExceptions()
        sources = GeoParquet.sources(out)
        for name, (geom, rows, rg, comp, enc, cover, sort) in GeoParquet.FIXTURES.items():
            path = out / f"{name}.parquet"
            if path.exists():
                continue
            lco = [f"ROW_GROUP_SIZE={rg}", f"COMPRESSION={comp}", f"GEOMETRY_ENCODING={enc}", f"WRITE_COVERING_BBOX={'YES' if cover else 'NO'}", f"SORT_BY_BBOX={'YES' if sort else 'NO'}"]
            publish(path, lambda tmp: gdal.VectorTranslate(str(tmp), str(sources[geom]), format="Parquet", layerCreationOptions=lco, limit=rows))
            print(f"{path.name}: {path.stat().st_size >> 20} MB", flush=True)
        publish(out / "_warmup.parquet", lambda tmp: gdal.VectorTranslate(str(tmp), str(sources["point"]), format="Parquet", limit=100))

    @classmethod
    def bboxes(cls, n: int) -> list[tuple[float, float, float, float]]:
        """The n boxes of 1/BOX x 1/BOX of the extent (1% of its area at 10), spread over it.

        Args:
            n: The number of boxes.

        Returns:
            `(min_x, min_y, max_x, max_y)` of each box.
        """
        x0, y0, x1, y1 = cls.EXTENT
        w, h = (x1 - x0) / cls.BOX, (y1 - y0) / cls.BOX
        corners = [(x0 + (x1 - x0 - w) * ((i * 0.37 + 0.45) % 1), y0 + (y1 - y0 - h) * ((i * 0.61 + 0.45) % 1)) for i in range(n)]
        return [(bx, by, bx + w, by + h) for bx, by in corners]

    COLUMNS = ["value", "class"]
    # 1% of the polygons or lines, 0.2% of the points: `WHERE_COLUMN < WHERE_BELOW`, which the
    # column's row group statistics prune
    WHERE_COLUMN, WHERE_BELOW = "id", 4000
    WHERE = f"{WHERE_COLUMN} < {WHERE_BELOW}"

    @classmethod
    def meta(cls, path: Path, access: str) -> dict | None:
        """What a read of a fixture needs, from the fixture's own chunk tables.

        Args:
            path: The fixture.
            access: The access pattern.

        Returns:
            `need_bytes` and `separated_xy` (whether the geometry's coordinates are in GeoArrow's
            separated encoding: the geometry column has more than one leaf, GDAL's own test).
        """
        import pyarrow.parquet as pq

        pf = pq.ParquetFile(path)
        md = pf.metadata
        geo = json.loads(md.metadata[b"geo"])
        gcol = geo["primary_column"]
        names = [md.schema.column(i).path for i in range(md.num_columns)]
        # The covering bbox columns, as the file's metadata names them (GDAL: `<geometry>_bbox`).
        cover = geo["columns"][gcol].get("covering", {}).get("bbox")
        boxes = cls.bboxes({"bbox": 1, "bbox16": 16, "threads4": 16}.get(access, 0))
        need = md.serialized_size + 8  # the footer
        for g in range(md.num_row_groups):
            rg = md.row_group(g)
            cols = {names[i]: rg.column(i) for i in range(md.num_columns)}
            if boxes and cover:
                stats = {k: cols[".".join(cover[k])].statistics for k in ("xmin", "ymin", "xmax", "ymax")}
                if all(st is not None and st.has_min_max for st in stats.values()):
                    s = {k: (st.min, st.max) for k, st in stats.items()}
                    hits = sum(1 for bx0, by0, bx1, by1 in boxes if s["xmin"][0] <= bx1 and s["xmax"][1] >= bx0 and s["ymin"][0] <= by1 and s["ymax"][1] >= by0)
                    if not hits:
                        continue
            if access == "where":
                st = cols[cls.WHERE_COLUMN].statistics
                if st is not None and st.has_min_max and st.min >= cls.WHERE_BELOW:
                    continue
            keep = [n for n in names if n.split(".")[0] in (gcol, *cls.COLUMNS)] if access == "columns" else names
            need += sum(cols[n].total_compressed_size for n in keep)
        # GeoArrow's separated encoding: the coordinates in x and y leaves (points and polygons)
        separated = sum(n.split(".")[0] == gcol for n in names) >= 2
        return {"need_bytes": need, "separated_xy": separated}

    @classmethod
    def reader(cls, tool: str, access: str, meta: dict):
        """How a tool reads a fixture in an access pattern.

        Args:
            tool: `terrio` or `gdal`.
            access: The access pattern.
            meta: What `meta` returned for the fixture.

        Returns:
            `(open, items, check, warm)`: `open(path)` opens the source, each item reads one part of
            it, `check` turns an item's result into `(sum, count)` after the timed read, and `warm` is the
            open and read of the warm-up file.
        """
        if tool == "terrio":
            import terrio.pyogrio as po

            def open_(p):
                return p  # a GeoParquet read opens the file: nothing is held between reads
        else:
            import pyogrio as po

            def open_(p):
                return _vsi(p)

        def read(p, **kw):
            return po.read_arrow(p, **kw)

        boxes = cls.bboxes({"bbox": 1, "bbox16": 16, "threads4": 16}.get(access, 0))
        if boxes:
            items = [lambda p, b=b: read(p, bbox=b) for b in boxes]
        elif access == "columns":
            items = [lambda p: read(p, columns=cls.COLUMNS)]
        elif access == "where" and tool == "terrio":  # terrio.pyogrio has no `where`: terrio's SQL
            import pyarrow as pa
            import terrio

            def where(p):
                layer = p.rsplit("/", 1)[-1].removesuffix(".parquet")
                return pa.table(terrio.sql(p, f"SELECT * FROM {layer} WHERE {cls.WHERE}"))

            items = [where]
        elif access == "where" and meta.get("separated_xy"):
            # GDAL's optimized filter drops every row group of separated coordinates when no
            # spatial filter is set: it tests their x/y statistics against an unset envelope
            # (GDAL 3.13.3, point and polygon fixtures). Its generic filter returns the rows.
            # The option is process-wide: this relies on the `where` read running alone in its
            # worker (`threads4` covers bbox reads only).
            def where(p):
                prev = po.get_gdal_config_option("OGR_PARQUET_OPTIMIZED_ATTRIBUTE_FILTER")
                po.set_gdal_config_options({"OGR_PARQUET_OPTIMIZED_ATTRIBUTE_FILTER": "NO"})
                try:
                    return read(p, where=cls.WHERE)
                finally:
                    po.set_gdal_config_options({"OGR_PARQUET_OPTIMIZED_ATTRIBUTE_FILTER": prev})

            items = [where]
        elif access == "where":
            items = [lambda p: read(p, where=cls.WHERE)]
        else:
            items = [lambda p: read(p)]
        # A `where` warms up with its own read: terrio's is its SQL, whose first table (and
        # pyarrow's import of pandas, about 110 ms) would otherwise fall in the timed read.
        warm = (open_, items[0] if access == "where" else lambda p: read(p))
        return open_, items, table_checksum, warm


# =============================================================================================
# FlatGeobuf


class FlatGeobuf:
    """FlatGeobuf fixtures (by geometry, with or without a spatial index) and their reads."""

    # name: (geometry, rows, spatial index); the features of GeoParquet's sources
    FIXTURES = {
        "poly_index": ("polygon", 400_000, True),
        "poly_noindex": ("polygon", 400_000, False),
        "point_index": ("point", 2_000_000, True),
        "point_noindex": ("point", 2_000_000, False),
        "line_index": ("line", 400_000, True),
        "line_noindex": ("line", 400_000, False),
    }
    # Every column; the geometry and two attributes (features are stored whole: the same bytes); a
    # bbox of 1% of the extent; 16 such bboxes. The boxes and columns are GeoParquet's.
    ACCESS = ["full", "columns", "bbox", "bbox16"]
    EXT = ".fgb"
    NODE_SIZE = 16  # of the packed R-tree GDAL writes (reference: GDAL 3.13.3)

    @staticmethod
    def axes(name: str) -> dict:
        """The values of the matrix's axes for a fixture.

        Args:
            name: The fixture's name.

        Returns:
            Its `codec`, `dtype` and `layout`.
        """
        geom, rows, index = FlatGeobuf.FIXTURES[name]
        return {"codec": "flatgeobuf", "dtype": geom, "layout": f"{'index' if index else 'no index'}/{rows}"}

    @staticmethod
    def make(out: Path) -> None:
        """Writes the format's fixtures that are not there yet, and its warm-up file.

        Args:
            out: The directory of the format's fixtures.
        """
        from osgeo import gdal

        gdal.UseExceptions()
        sources = GeoParquet.sources(out)
        for name, (geom, rows, index) in FlatGeobuf.FIXTURES.items():
            path = out / f"{name}.fgb"
            if path.exists():
                continue
            lco = [f"SPATIAL_INDEX={'YES' if index else 'NO'}"]
            publish(path, lambda tmp: gdal.VectorTranslate(str(tmp), str(sources[geom]), format="FlatGeobuf", layerCreationOptions=lco, limit=rows))
            print(f"{path.name}: {path.stat().st_size >> 20} MB", flush=True)
        publish(out / "_warmup.fgb", lambda tmp: gdal.VectorTranslate(str(tmp), str(sources["point"]), format="FlatGeobuf", limit=100))

    @staticmethod
    def levels(count: int) -> list[tuple[int, int]]:
        """The node ranges `[start, end)` of each level of a packed R-tree, the leaves first.

        Args:
            count: The number of features.

        Returns:
            The ranges; the root's is last, and first in the file.

        Raises:
            ValueError: If there are no features, or the header does not give their count (-1).
        """
        if count < 0:
            raise ValueError("a spatial index of an unknown feature count")
        if count == 0:
            raise ValueError("a spatial index of no features")
        counts, n = [count], count
        while True:  # the root is a level of its own, even for a few features
            n = -(-n // FlatGeobuf.NODE_SIZE)
            counts.append(n)
            if n == 1:
                break
        out, end = [], sum(counts)
        for c in counts:
            out.append((end - c, end))
            end -= c
        return out

    @staticmethod
    def meta(path: Path, access: str) -> dict | None:
        """What a read of a fixture needs, from the fixture's own header, index and features.

        The header and every feature, for a whole read or a bbox without an index; for a bbox
        through the index, the header, the index nodes on the way and the features found. As in the
        other formats, a node or feature that several of `bbox16`'s boxes touch counts once.

        Args:
            path: The fixture.
            access: The access pattern.

        Returns:
            `need_bytes`.

        Raises:
            ValueError: If the index does not describe the file's features.
        """
        import numpy as np
        from osgeo import ogr

        _, _, index = FlatGeobuf.FIXTURES[path.stem]
        size = path.stat().st_size
        if not index:
            return {"need_bytes": size}
        ogr.UseExceptions()
        ds = ogr.Open(str(path))
        count = ds.GetLayer(0).GetFeatureCount()  # from the header
        ds = None
        levels = FlatGeobuf.levels(count)
        item = np.dtype([("x0", "<f8"), ("y0", "<f8"), ("x1", "<f8"), ("y1", "<f8"), ("off", "<u8")])
        # Only the bytes used are read: without `VmHWM`, a worker's peak memory is `ru_maxrss`,
        # which can include the runner's.
        with open(path, "rb") as f:
            fd = f.fileno()
            header = 12 + struct.unpack("<I", os.pread(fd, 4, 8))[0]  # magic bytes, header length, header
            num_nodes = levels[0][1]  # the leaves end the index: every node precedes the data
            data = header + num_nodes * 40

            def nodes(a, b):
                """The index nodes `[a, b)`."""
                return np.frombuffer(os.pread(fd, (b - a) * 40, header + a * 40), item)

            def feature(off):
                """The size of the feature at `off` in the data section, its size prefix included."""
                return 4 + struct.unpack("<I", os.pread(fd, 4, data + off))[0]

            # The features follow the leaves: the first leaf's starts the data, the last's ends the file.
            first, last = int(nodes(levels[0][0], levels[0][0] + 1)["off"][0]), int(nodes(num_nodes - 1, num_nodes)["off"][0])
            if first != 0 or data + last + feature(last) != size:
                raise ValueError(f"{path.name}: the spatial index does not describe the features")
            boxes = GeoParquet.bboxes({"bbox": 1, "bbox16": 16}.get(access, 0))
            if not boxes:  # every feature, after the index
                return {"need_bytes": size - (data - header)}
            visited, hits = set(), set()
            for bx0, by0, bx1, by1 in boxes:
                current = [levels[-1]]
                for level in range(len(levels) - 1, -1, -1):
                    below = []
                    for a, b in current:
                        visited.add((a, b))
                        n = nodes(a, b)
                        found = n["off"][(n["x0"] <= bx1) & (n["y0"] <= by1) & (n["x1"] >= bx0) & (n["y1"] >= by0)]
                        if level == 0:
                            hits.update(found.tolist())
                        else:  # the index of the child node's first item
                            below += [(int(o), min(int(o) + FlatGeobuf.NODE_SIZE, levels[level - 1][1])) for o in found]
                    current = below
            return {"need_bytes": header + sum(b - a for a, b in visited) * 40 + sum(feature(o) for o in hits)}

    @staticmethod
    def reader(tool: str, access: str, meta: dict):
        """How a tool reads a fixture in an access pattern.

        terrio reads a bbox with `open_vector`, the reader that searches the spatial index, and
        every feature or two columns with `open_stream`, the reader that selects columns. GDAL reads
        all three with pyogrio's `read_arrow`.

        Args:
            tool: `terrio` or `gdal`.
            access: The access pattern.
            meta: What `meta` returned for the fixture.

        Returns:
            `(open, items, check, warm)`: `open(path)` opens the source, each item reads one part of
            it, `check` turns an item's result into `(sum, count)` after the timed read, and `warm` is the
            open and read of the warm-up file.
        """
        if tool == "terrio":
            import pyarrow as pa
            import terrio

            def open_(p):
                return p  # nothing is held between reads

            def read(p, bbox=None, columns=None):
                if bbox is not None:
                    return pa.table(terrio.open_vector(p, bbox=bbox).layers[0])
                return pa.table(terrio.open_stream(p, columns=columns))
        else:
            def open_(p):
                return _vsi(p)

            def read(p, **kw):
                return gdal_read_arrow(p, **kw)

        boxes = GeoParquet.bboxes({"bbox": 1, "bbox16": 16}.get(access, 0))
        if boxes:
            items = [lambda p, b=b: read(p, bbox=b) for b in boxes]
        elif access == "columns":
            items = [lambda p: read(p, columns=GeoParquet.COLUMNS)]
        else:
            items = [lambda p: read(p)]
        warm = (open_, lambda p: read(p))
        return open_, items, table_checksum, warm


# =============================================================================================
# Operations: an operation's output, in memory, against GDAL's, pixel by pixel or feature by feature.


def compare_raster(out, ref, tol: float) -> dict:
    """terrio's output of an operation against GDAL's, pixel by pixel.

    The rules are `scripts/compare_ops_with_gdal.py`'s, but stricter for nodata: that script
    compares only the pixels valid in GDAL's output, while here every pixel counts, nodata
    included: equal values (NaN with NaN) agree, and a pixel differs by `|terrio - GDAL|`
    (infinite where one is NaN). A different shape, type, CRS, geotransform
    (by more than 1e-6 pixel) or nodata value (in the output's type) puts every pixel beyond the
    tolerance.

    Args:
        out: terrio's output, a `terrio.Raster`.
        ref: GDAL's output, a `gdal.Dataset`.
        tol: The largest difference a pixel may have.

    Returns:
        `n` pixels, `differing` (not equal), `beyond_tol`, `max_diff` (finite differences),
        `tol` and `mismatch` (what else differs, or an empty string).
    """
    import numpy as np
    from osgeo import osr

    g = ref.ReadAsArray().reshape(ref.RasterCount, ref.RasterYSize, ref.RasterXSize)
    t = np.asarray(out.read())
    t = t.reshape(-1, *t.shape[-2:])
    nd, gnd = out.nodata, ref.GetRasterBand(1).GetNoDataValue()
    gt, ggt = out.transform, ref.GetGeoTransform()
    srs = osr.SpatialReference()
    if out.crs_wkt:
        srs.ImportFromWkt(out.crs_wkt)

    def held(v):  # a float nodata as the pixels hold it: 3.402823466e+38 is float32's largest
        return float(np.asarray(v).astype(g.dtype)) if v is not None and g.dtype.kind == "f" else v

    a, b = held(nd), held(gnd)
    same_nodata = a == b or (a is not None and b is not None and math.isnan(a) and math.isnan(b))
    mismatch = [
        what for what, bad in (
            (f"shape {t.shape} vs {g.shape}", t.shape != g.shape),
            (f"type {t.dtype} vs {g.dtype}", t.dtype != g.dtype),
            ("crs", not srs.IsSame(ref.GetSpatialRef() or osr.SpatialReference(), [
                "IGNORE_DATA_AXIS_TO_SRS_AXIS_MAPPING=YES", "CRITERION=EQUIVALENT_EXCEPT_AXIS_ORDER_GEOGCRS"])),
            (f"geotransform {gt} vs {ggt}", max(abs(a - b) for a, b in zip(gt, ggt, strict=True)) > 1e-6 * abs(ggt[1])),
            (f"nodata {nd} vs {gnd}", not same_nodata),
        ) if bad
    ]
    res = {"n": int(g.size), "tol": tol, "mismatch": "; ".join(mismatch)}
    if t.shape != g.shape:
        return {**res, "differing": res["n"], "beyond_tol": res["n"], "max_diff": math.inf}
    with np.errstate(invalid="ignore"):
        diff = np.abs(t.astype("float64") - g)
    diff[(t == g) | (np.isnan(t) & np.isnan(g))] = 0
    diff[np.isnan(diff)] = np.inf
    finite = diff[np.isfinite(diff)]
    return {**res, "differing": int(np.count_nonzero(diff)), "max_diff": float(finite.max()) if finite.size else 0.0,
            "beyond_tol": res["n"] if mismatch else int((diff > tol).sum())}


class _Operation:
    """An operation on the GeoTIFF fixtures of a DEM, timed from the path to the output in memory.

    Each access pattern is one operation with its options (`CASES`); `_t1` cases run it with one
    thread in both tools. A worker runs the operation on the warm-up file first, for its one-time
    costs (CRS database, thread pools). After the timing, a terrio sample computes GDAL's output in
    its process and compares the two (`compare`: pixel by pixel, `compare_raster`).
    """

    COMPARES_OUTPUT = True  # `check` compares the output with GDAL's: the worker hashes no values
    compare = staticmethod(compare_raster)  # `(terrio's output, GDAL's, tolerance)`
    DIR = "geotiff"  # the inputs are GeoTIFF fixtures
    EXT = ".tif"
    SOURCES = ["local"]
    FIXTURES = {"f32_none": GeoTiff.FIXTURES["f32_none"]}  # a 4096 x 4096 float32 DEM, uncompressed
    CASES: dict = {}
    make = staticmethod(GeoTiff.make)
    axes = staticmethod(GeoTiff.axes)

    @staticmethod
    def meta(path: Path, access: str) -> dict:
        """What an operation reads: the whole of the fixture's full resolution.

        Args:
            path: The fixture.
            access: The operation.

        Returns:
            `need_bytes` and the fixture's `path`.
        """
        return {"need_bytes": GeoTiff.meta(path, "full")["need_bytes"], "path": str(path)}

    @classmethod
    def reader(cls, tool: str, access: str, meta: dict):
        """How a tool runs an operation on a fixture.

        Args:
            tool: `terrio` or `gdal`.
            access: The operation.
            meta: What `meta` returned for the fixture.

        Returns:
            `(open, items, check, warm)` as the formats' readers return them; `check` returns
            `(values beyond the tolerance, values, compare's result)` for terrio.
        """
        if access.endswith("_t1"):  # before terrio's and GDAL's thread pools start
            os.environ["RAYON_NUM_THREADS"] = os.environ["GDAL_NUM_THREADS"] = "1"
        run = cls.op(tool, access)  # a terrio worker loads GDAL only for the check, after the timing

        def check(out):
            if tool == "gdal":
                return 0.0, cls.size(out)
            c = cls.compare(out, cls.op("gdal", access)(meta["path"]), cls.CASES[access][-1])
            return float(c["beyond_tol"]), c["n"], c

        return (lambda p: p), [run], check, ((lambda p: p), lambda p: run(p, warm=True))

    @staticmethod
    def size(out) -> int:
        """The values of GDAL's output: its pixels.

        Args:
            out: GDAL's output.

        Returns:
            The count.
        """
        return out.RasterCount * out.RasterXSize * out.RasterYSize


class Warp(_Operation):
    """Reprojection of a UTM DEM to WGS 84 longitudes and latitudes, as `gdalwarp -t_srs EPSG:4326`.

    Reference: GDAL 3.13.3.
    """

    # access: (resampling, output width (0: GDAL's default, about the source's resolution), tolerance)
    # Tolerances as compare_ops_with_gdal.py's: nearest exact, interpolating resamplings 1e-2.
    CASES = {
        "near": ("near", 0, 0.0),
        "bilinear": ("bilinear", 0, 1e-2),
        "cubic": ("cubic", 0, 1e-2),
        "bilinear_t1": ("bilinear", 0, 1e-2),
        "bilinear_ts8192": ("bilinear", 8192, 1e-2),  # about 2x upsampled
        "bilinear_ts1024": ("bilinear", 1024, 1e-2),  # about 4x downsampled, from an overview
        "average_ts1024": ("average", 1024, 1e-2),  # GDAL weighs footprint-edge pixels differently (#703)
    }
    ACCESS = list(CASES)

    @staticmethod
    def op(tool: str, access: str):
        """An operation's call.

        terrio reproduces GDAL 3.13's kernels and chunk-dependent sampling (`kernel_version="3.13"`,
        `grid_invariant=False`): its default, grid-invariant sampling gives other values.

        Args:
            tool: `terrio` or `gdal`.
            access: The operation.

        Returns:
            `op(path, warm=False)`, which returns the output in memory; `warm` runs it on the
            warm-up file, which has no CRS, at its own size.
        """
        resampling, width, _ = Warp.CASES[access]
        threads = os.environ.get("GDAL_NUM_THREADS", "1")
        if tool == "terrio":
            import terrio

            def op(p, warm=False):
                size = {"ts": (width, 0)} if width and not warm else {}
                return terrio.warp(p, s_srs="EPSG:32631" if warm else None, t_srs="EPSG:4326", resampling=resampling,
                                   kernel_version="3.13", grid_invariant=False, **size)
        else:
            from osgeo import gdal

            gdal.UseExceptions()

            def op(p, warm=False):
                size = {"width": width, "height": 0} if width and not warm else {}
                return gdal.Warp("", p, format="MEM", srcSRS="EPSG:32631" if warm else None, dstSRS="EPSG:4326",
                                 resampleAlg=resampling, multithread=threads != "1",
                                 warpOptions=[f"NUM_THREADS={threads}"], **size)
        return op


class Terrain(_Operation):
    """Terrain products of a DEM, as `gdaldem`, and the raster analyses `gdal_proximity` and `gdal_calc`.

    Reference: GDAL 3.13.3.
    """

    FIXTURES = {**_Operation.FIXTURES, "u8_none": GeoTiff.FIXTURES["u8_none"]}
    # access: (input fixture, operation, its argument, tolerance)
    CASES = {
        "slope": ("f32_none", "slope", "3.13", 0.0),  # the argument: terrio's GDAL arithmetic
        "hillshade": ("f32_none", "hillshade", "3.13", 1.0),  # GDAL 3.13 rounds hillshade per CPU (SIMD): 1 DN
        # terrio has no GDAL 3.13 aspect: the 3.12 arithmetic differs by float32 rounding (one ulp is
        # 3.05e-5 degrees from 256 to 360)
        "aspect": ("f32_none", "aspect", "3.12", 1e-4),
        "slope_t1": ("f32_none", "slope", "3.13", 0.0),
        "hillshade_t1": ("f32_none", "hillshade", "3.13", 1.0),
        "aspect_t1": ("f32_none", "aspect", "3.12", 1e-4),
        # pixel distances to the 8-bit fixture's 255s, as `gdal_proximity.py -values 255`
        "proximity": ("u8_none", "proximity", "255", 0.0),
        "proximity_t1": ("u8_none", "proximity", "255", 0.0),
        "calc": ("f32_none", "calc", "sqrt(abs(A)) * 2 + A / 3", 0.0),  # as `gdal_calc.py --calc`
    }
    ACCESS = list(CASES)

    @classmethod
    def meta(cls, path: Path, access: str) -> dict | None:
        """What an operation reads, for its own input fixture only.

        Args:
            path: The fixture.
            access: The operation.

        Returns:
            As `_Operation.meta`, or `None` for another operation's input.
        """
        return _Operation.meta(path, access) if path.stem == cls.CASES[access][0] else None

    @staticmethod
    def op(tool: str, access: str):
        """An operation's call.

        Args:
            tool: `terrio` or `gdal`.
            access: The operation.

        Returns:
            `op(path, warm=False)`, which returns the output in memory.
        """
        _, what, arg, _ = Terrain.CASES[access]
        if tool == "terrio":
            import terrio

            if what == "proximity":
                return lambda p, warm=False: terrio.proximity(p, values=[int(arg)])
            if what == "calc":
                return lambda p, warm=False: terrio.calc(arg, A=p)
            return lambda p, warm=False: terrio.dem(p, what, kernel_version=arg)
        from osgeo import gdal

        gdal.UseExceptions()

        if what == "proximity":

            def proximity(p, warm=False):
                src = gdal.Open(p)
                out = gdal.GetDriverByName("MEM").Create("", src.RasterXSize, src.RasterYSize, 1, gdal.GDT_Float32)
                out.SetGeoTransform(src.GetGeoTransform())
                out.SetProjection(src.GetProjection())
                gdal.ComputeProximity(src.GetRasterBand(1), out.GetRasterBand(1), [f"VALUES={arg}"])
                return out

            return proximity
        if what == "calc":
            from osgeo_utils.gdal_calc import Calc

            return lambda p, warm=False: Calc(arg, A=p, outfile="", format="MEM", quiet=True)
        return lambda p, warm=False: gdal.DEMProcessing("", p, what, format="MEM")



# ======================================================================================# GeoPackage (vector)


def _varint(b: bytes, i: int) -> int:
    """An SQLite variable-length integer.

    Args:
        b: The bytes.
        i: Where the integer starts.

    Returns:
        Its value.
    """
    v = 0
    for k in range(8):
        v = (v << 7) | (b[i + k] & 0x7F)
        if b[i + k] < 0x80:
            return v
    return (v << 8) | b[i + 8]


class GeoPackage:
    """GeoPackage feature tables (by geometry, R-tree and spatial order of the rows) and their reads.

    terrio reads a file a page at a time (`terrio.open_stream`), a URL's pages by range requests
    as GDAL does. Its `where` is `terrio.sql`, which streams a local file's table, decoding the
    geometries of the matching rows only, and reads a URL whole through `terrio.open_vector`.
    """

    # name: (geometry, rows, R-tree, rows sorted along a Hilbert curve)
    FIXTURES = {
        "poly_rtree_sorted": ("polygon", 400_000, True, True),
        "poly_rtree_unsorted": ("polygon", 400_000, True, False),
        "poly_nortree_sorted": ("polygon", 400_000, False, True),
        "line_rtree_sorted": ("line", 400_000, True, True),
        "point_rtree_sorted": ("point", 2_000_000, True, True),
        "point_rtree_unsorted": ("point", 2_000_000, True, False),
    }
    # GeoParquet's: every column; the geometry and two attributes; a bbox of 1% of the extent; 16
    # bboxes; N threads sharing the 16 (`THREAD_COUNTS`); the attribute filter `id < 4000`.
    ACCESS = ["full", "columns", "bbox", "bbox16", "threads4", "where"]
    EXT = ".gpkg"
    LAYER = "data"

    @staticmethod
    def axes(name: str) -> dict:
        """The values of the matrix's axes for a fixture.

        Args:
            name: The fixture's name.

        Returns:
            Its `codec`, `dtype` and `layout`.
        """
        geom, rows, rtree, sort = GeoPackage.FIXTURES[name]
        return {
            "codec": "rtree" if rtree else "no rtree",
            "dtype": geom,
            "layout": f"{rows // 1000}k rows/{'sorted' if sort else 'unsorted'}",
        }

    @staticmethod
    def make(out: Path) -> None:
        """Writes the format's fixtures that are not there yet, and its warm-up file.

        Args:
            out: The directory of the format's fixtures.
        """
        from osgeo import gdal

        gdal.UseExceptions()
        sources = GeoParquet.sources(out)  # rows in `id` order: unsorted in space
        for name, (geom, rows, rtree, sort) in GeoPackage.FIXTURES.items():
            path = out / f"{name}.gpkg"
            if path.exists():
                continue

            def write(tmp, src=str(sources[geom]), rows=rows, rtree=rtree, sort=sort, name=name):
                lco = [f"SPATIAL_INDEX={'YES' if rtree else 'NO'}"]
                if not sort:
                    gdal.VectorTranslate(str(tmp), src, format="GPKG", layerName=GeoPackage.LAYER, layerCreationOptions=lco, limit=rows)
                    return
                # FlatGeobuf's spatial index orders the features along a Hilbert curve.
                hilbert = f"/vsimem/{name}.fgb"
                try:
                    gdal.VectorTranslate(hilbert, src, format="FlatGeobuf", layerCreationOptions=["SPATIAL_INDEX=YES"], limit=rows)
                    gdal.VectorTranslate(str(tmp), hilbert, format="GPKG", layerName=GeoPackage.LAYER, layerCreationOptions=lco)
                finally:
                    gdal.Unlink(hilbert)

            publish(path, write)
            print(f"{path.name}: {path.stat().st_size >> 20} MB", flush=True)
        publish(out / "_warmup.gpkg", lambda tmp: gdal.VectorTranslate(str(tmp), str(sources["point"]), format="GPKG", layerName=GeoPackage.LAYER, limit=100))

    @staticmethod
    def leaves(f, page_size: int, root: int) -> list[tuple[float, int, tuple[int, ...]]]:
        """The leaf pages of a table b-tree, in rowid order, from its interior pages.

        Args:
            f: The database file, opened in binary.
            page_size: Its page size.
            root: The table's root page.

        Returns:
            `(largest rowid it can hold, page, interior pages above it)` of each leaf.
        """
        out = []

        def walk(page: int, hi: float, up: tuple[int, ...]) -> None:
            f.seek((page - 1) * page_size)
            p = f.read(page_size)
            h = 100 if page == 1 else 0  # page 1 starts with the file header
            if p[h] == 0x0D:
                out.append((hi, page, up))
                return
            if p[h] != 0x05:
                raise ValueError(f"page {page} is not a table b-tree page")
            n, right = struct.unpack_from(">H", p, h + 3)[0], struct.unpack_from(">I", p, h + 8)[0]
            for i in range(n):
                cell = struct.unpack_from(">H", p, h + 12 + 2 * i)[0]
                # (left child, key): the child holds the rowids up to the key
                walk(struct.unpack_from(">I", p, cell)[0], _varint(p, cell + 4), (*up, page))
            walk(right, hi, (*up, page))

        walk(root, math.inf, ())
        return out

    @staticmethod
    def rtree(con, name: str, boxes) -> tuple[set[int], int]:
        """The rowids an R-tree gives for boxes, and the bytes of the nodes it visits for them.

        Args:
            con: The database's sqlite3 connection.
            name: The R-tree (`rtree_<table>_<column>`), read from its `_node` table.
            boxes: `(min_x, min_y, max_x, max_y)` of each box.

        Returns:
            The rowids whose boxes intersect any of them, and the visited nodes' bytes.
        """

        def node(n):
            return con.execute(f'SELECT data FROM "{name}_node" WHERE nodeno = ?', (n,)).fetchone()[0]

        root = node(1)
        ids, need, stack = set(), 0, [(root, struct.unpack_from(">H", root)[0])]  # (node, height)
        while stack:
            data, height = stack.pop()
            need += len(data)
            for i in range(struct.unpack_from(">H", data, 2)[0]):
                # (rowid or child node, min x, max x, min y, max y), big-endian float32 bounds
                key, x0, x1, y0, y1 = struct.unpack_from(">q4f", data, 4 + 24 * i)
                if any(x0 <= bx1 and x1 >= bx0 and y0 <= by1 and y1 >= by0 for bx0, by0, bx1, by1 in boxes):
                    if height:
                        stack.append((node(key), height - 1))
                    else:
                        ids.add(key)
        return ids, need

    @staticmethod
    def meta(path: Path, access: str) -> dict | None:
        """What a read of a fixture needs, from the fixture's own b-tree and R-tree pages.

        The schema's pages, then: a bbox read through an R-tree, the nodes it visits and the leaf
        pages (and the interior pages above them) of the rows it gives; any other read, the whole
        table, as the fixtures have no attribute index and a row's columns share its page.

        Args:
            path: The fixture.
            access: The access pattern.

        Returns:
            `{"need_bytes": ...}`: the bytes the access needs, from the schema, the R-tree and the
            leaf pages.
        """
        import bisect
        import sqlite3

        # Read only, never writing the fixture; the path as a URI, so a `#` or `?` in it stays a path.
        con = sqlite3.connect(f"{Path(path).resolve().as_uri()}?immutable=1", uri=True)
        try:
            page_size = con.execute("PRAGMA page_size").fetchone()[0]
            roots = dict(con.execute("SELECT name, rootpage FROM sqlite_master WHERE type = 'table'"))
            gcol = con.execute("SELECT column_name FROM gpkg_geometry_columns WHERE table_name = ?", (GeoPackage.LAYER,)).fetchone()[0]
            with open(path, "rb") as f:
                leaves = GeoPackage.leaves(f, page_size, roots[GeoPackage.LAYER])
                # The schema a read looks up: the GeoPackage tables present, every page of each.
                schema = sum(
                    len({p for _, leaf, up in GeoPackage.leaves(f, page_size, roots[t]) for p in (leaf, *up)})
                    for t in ("gpkg_contents", "gpkg_geometry_columns", "gpkg_spatial_ref_sys", "gpkg_extensions", "gpkg_ogr_contents")
                    if t in roots
                )
            boxes = GeoParquet.bboxes({"bbox": 1, "bbox16": 16, "threads4": 16}.get(access, 0))
            rtree = f"rtree_{GeoPackage.LAYER}_{gcol}"
            need = (1 + schema) * page_size  # page 1 (sqlite_master) and the schema tables' pages
            if boxes and f"{rtree}_node" in roots:
                ids, nodes = GeoPackage.rtree(con, rtree, boxes)
                keys = [hi for hi, _, _ in leaves]
                hit = {bisect.bisect_left(keys, i) for i in ids}
                pages = {leaves[k][1] for k in hit} | {p for k in hit for p in leaves[k][2]}
                need += nodes + page_size * len(pages)
            else:
                need += page_size * len({p for _, leaf, up in leaves for p in (leaf, *up)})
        finally:
            con.close()
        return {"need_bytes": need}

    @staticmethod
    def reader(tool: str, access: str, meta: dict):
        """How a tool reads a fixture in an access pattern.

        Args:
            tool: `terrio` or `gdal`.
            access: The access pattern.
            meta: What `meta` returned for the fixture.

        Returns:
            `(open, items, check, warm)`: `open(path)` opens the source, each item reads one part of
            it, `check` turns an item's result into `(sum, count)` after the timed read, and `warm` is the
            open and read of the warm-up file.
        """
        import pyarrow as pa

        if tool == "terrio":
            import terrio

            def open_(p):
                return p  # each read opens the file: nothing is held between reads

            def read(p, **kw):
                return pa.table(terrio.open_stream(p, **kw))
        else:
            def open_(p):
                return _vsi(p)

            def read(p, **kw):
                return gdal_read_arrow(p, **kw)

        boxes = GeoParquet.bboxes({"bbox": 1, "bbox16": 16, "threads4": 16}.get(access, 0))
        if boxes:
            items = [lambda p, b=b: read(p, bbox=b) for b in boxes]
        elif access == "columns":
            items = [lambda p: read(p, columns=GeoParquet.COLUMNS)]
        elif access == "where" and tool == "terrio":  # terrio's stream has no `where`: terrio's SQL
            items = [lambda p: pa.table(terrio.sql(p, f"SELECT * FROM {GeoPackage.LAYER} WHERE {GeoParquet.WHERE}"))]
        elif access == "where":
            items = [lambda p: read(p, where=GeoParquet.WHERE)]
        else:
            items = [read]
        warm = (open_, read)
        return open_, items, table_checksum, warm


FORMATS = {"geotiff": GeoTiff, "zarr": Zarr, "geoparquet": GeoParquet, "flatgeobuf": FlatGeobuf, "geopackage": GeoPackage}

# The source files each format's reads go through, as fnmatch patterns from the repository root
# (`*` crosses directories): a pull request that changes one is worth that format's matrix. The
# shared I/O, threading and dependency files count for every format.
_SHARED = [
    "Cargo.lock",
    "crates/terrio/src/http*",
    "crates/terrio/src/block_cache.rs",
    "crates/terrio/src/par.rs",
    "crates/terrio/src/vfs.rs",
    "crates/terrio/src/vsi*",
    "crates/terrio/src/memory*",
    "crates/terrio/src/zstandard.rs",
]
PATHS = {
    "geotiff": [
        "crates/terrio/src/geotiff.rs",
        "crates/terrio/src/cog.rs",
        "crates/terrio/src/tiff_*",
        "crates/terrio/src/float_read.rs",
        "crates/terrio/src/resampled_read.rs",
        "crates/terrio/src/sparse.rs",
        "crates/terrio/src/jpeg/*",
        "crates/terrio/src/deflate_compress.rs",
        "crates/terrio/src/drivers/webp*",
        "crates/terrio/src/drivers/gdal_overview.rs",
        "python/python/terrio/rio/*",
        "python/src/pixel.rs",
        "python/src/raster.rs",
    ],
    "zarr": [
        "crates/terrio/src/drivers/zarr*",
        "crates/terrio/src/multidim/*",
        "python/src/multidim.rs",
        "python/src/raster.rs",
    ],
    "geoparquet": [
        "crates/terrio/src/drivers/vector/geoparquet*",
        "crates/terrio/src/drivers/vector/wkb.rs",
        "crates/terrio/src/parquet_metadata.rs",
        "crates/terrio/src/arrow.rs",
        "crates/terrio/src/stream/*",
        "python/src/stream.rs",
        "python/src/arrow.rs",
        "python/python/terrio/pyogrio/*",
    ],
    "flatgeobuf": [
        "crates/terrio/src/drivers/vector/flatgeobuf.rs",
        "crates/terrio/src/drivers/vector/mod.rs",
        "crates/terrio/src/arrow.rs",
        "crates/terrio/src/stream/*",
        "python/src/stream.rs",
        "python/src/vector.rs",
        "python/src/arrow.rs",
    ],
    "geopackage": [
        "crates/terrio/src/drivers/vector/gpkg_read.rs",
        "crates/terrio/src/drivers/vector/mod.rs",  # the eager read `terrio.sql` opens
        "crates/terrio/src/drivers/vector/wkb.rs",
        "crates/terrio/src/drivers/sqlite.rs",
        "crates/terrio/src/drivers/sqlite_repack.rs",
        "crates/terrio/src/stream/*",
        "crates/terrio/src/arrow.rs",
        "crates/terrio/src/ops/sql.rs",
        "crates/terrio/src/ops/sql/*",
        "python/src/stream.rs",
        "python/src/arrow.rs",
        "python/src/ops.rs",  # `terrio.sql`, the `where` read
    ],
}


# =============================================================================================
# Shapefile


class Shapefile:
    """Shapefiles (by geometry, with or without a `.qix` spatial index, by encoding) and their reads.

    A shapefile is several files (`.shp`, `.shx`, `.dbf`, `.prj`, `.cpg` and `.qix`): each fixture
    is a directory holding one, so a case's HTTP requests are those under the fixture's name.
    terrio reads a bbox with `terrio.open_vector`, and every feature or two columns with
    `terrio.open_stream`. A bbox read searches the `.qix` of a local file, and of a URL by range
    requests, fetching the `.shx` entries, `.shp` records and `.dbf` rows of the shapes it finds, as
    GDAL does; a URL without a `.qix` (or `.shx`), and a read of every feature or two columns,
    download the `.shp`, `.shx`, `.dbf`, `.prj` and `.cpg` whole before reading them.
    """

    # name: (geometry, rows, .qix, encoding); the features of GeoParquet's sources. The encoding is
    # GDAL's `ENCODING` creation option: a `.cpg` naming it, or with `LDID/<n>` no `.cpg` and the
    # `.dbf` header's language driver id n (77: GBK, code page 936), as older files declare it.
    # Outside UTF-8, the `class` values with an `e` take `TEXT`'s character for the encoding, so
    # that decoding them is measured: single-byte Western and Cyrillic, multi-byte Japanese and
    # Chinese.
    FIXTURES = {
        "poly_qix": ("polygon", 400_000, True, "UTF-8"),
        "poly_noindex": ("polygon", 400_000, False, "UTF-8"),
        "poly_latin1": ("polygon", 400_000, False, "LATIN1"),
        "poly_cp1251": ("polygon", 400_000, False, "CP1251"),
        "poly_cp932": ("polygon", 400_000, False, "CP932"),
        "poly_ldid77": ("polygon", 400_000, False, "LDID/77"),
        "point_qix": ("point", 2_000_000, True, "UTF-8"),
        "point_noindex": ("point", 2_000_000, False, "UTF-8"),
        "line_qix": ("line", 400_000, True, "UTF-8"),
        "line_noindex": ("line", 400_000, False, "UTF-8"),
    }
    # GeoParquet's: every column; the geometry and two attributes; a bbox of 1% of the extent; 16
    # bboxes; N threads sharing the 16 (`THREAD_COUNTS`).
    ACCESS = ["full", "columns", "bbox", "bbox16", "threads4"]
    EXT = ""  # a fixture is a directory
    TEXT = {"LATIN1": "é", "CP1251": "ж", "CP932": "森", "LDID/77": "林"}

    @staticmethod
    def axes(name: str) -> dict:
        """The values of the matrix's axes for a fixture.

        Args:
            name: The fixture's name.

        Returns:
            Its `codec`, `dtype` and `layout`.
        """
        geom, rows, qix, encoding = Shapefile.FIXTURES[name]
        return {"codec": encoding, "dtype": geom, "layout": f"{'qix' if qix else 'no index'}/{rows}"}

    @staticmethod
    def make(out: Path) -> None:
        """Writes the format's fixtures that are not there yet, and its warm-up file.

        Args:
            out: The directory of the format's fixtures.
        """
        from osgeo import gdal

        gdal.UseExceptions()
        sources = GeoParquet.sources(out)

        def write(tmp, src, rows, lco, **kw):
            tmp.mkdir()
            gdal.VectorTranslate(str(tmp / f"{tmp.name}.shp"), str(src), format="ESRI Shapefile", layerCreationOptions=lco, limit=rows, **kw)

        for name, (geom, rows, qix, encoding) in Shapefile.FIXTURES.items():
            path = out / name
            if path.exists():
                continue
            lco = [f"SPATIAL_INDEX={'YES' if qix else 'NO'}", f"ENCODING={encoding}"]
            sql = {}
            if encoding != "UTF-8":
                text = f"SELECT id, value, REPLACE(class, 'e', '{Shapefile.TEXT[encoding]}') AS class, year, geometry FROM data"
                sql = {"SQLStatement": text, "SQLDialect": "SQLITE"}
            publish(path, lambda tmp: write(tmp, sources[geom], rows, lco, **sql))
            print(f"{name}: {sum(f.stat().st_size for f in path.iterdir()) >> 20} MB", flush=True)
        publish(out / "_warmup", lambda tmp: write(tmp, sources["point"], 100, ["ENCODING=UTF-8"]))

    @staticmethod
    def quadtree(path: Path, boxes) -> tuple[set[int], int]:
        """The shapes a `.qix` quadtree gives for boxes, and the bytes of the nodes its search reads.

        The search matches shapelib's, written from its file layout rather than translated from
        its code (reference: GDAL 3.13.3): it reads a node's offset, bounds and
        shape count (40 bytes), skips the node and its subtree when the box misses its bounds, and
        otherwise reads its shape ids and child count and searches its children. A node several
        boxes read counts once.

        Args:
            path: The `.qix` file.
            boxes: `(min_x, min_y, max_x, max_y)` of each box.

        Returns:
            The ids of the shapes in the nodes the boxes intersect, and the bytes of the nodes read.

        Raises:
            ValueError: If the file is not a `.qix` quadtree.
        """
        data = path.read_bytes()  # 4 bytes a shape and 44 a node
        if data[:3] != b"SQT" or data[3] not in (1, 2):
            raise ValueError(f"{path.name}: not a .qix quadtree")
        order = "<" if data[3] == 1 else ">"
        ids, read = set(), {}

        def search(pos, box):
            """Searches the subtree at `pos` and returns where it ends."""
            offset, x0, y0, x1, y1, n = struct.unpack_from(f"{order}i4di", data, pos)
            end = pos + 44 + 4 * n  # past the ids and the child count; the children follow
            if x0 > box[2] or x1 < box[0] or y0 > box[3] or y1 < box[1]:
                read[pos] = max(read.get(pos, 0), 40)
                return end + offset  # the offset is the children's size
            read[pos] = 44 + 4 * n
            ids.update(struct.unpack_from(f"{order}{n}i", data, pos + 40))
            pos = end
            for _ in range(struct.unpack_from(f"{order}i", data, end - 4)[0]):
                pos = search(pos, box)
            return pos

        for box in boxes:
            search(16, box)  # after the 16-byte header
        return ids, sum(read.values())

    @staticmethod
    def found(shp: Path, n: int) -> frozenset[int]:
        """The features GDAL's spatial filter gives for n of GeoParquet's boxes, through any `.qix`.

        Args:
            shp: The `.shp` file.
            n: The number of boxes.

        Returns:
            Their feature ids, the shapes' record numbers from 0.
        """
        from osgeo import ogr

        ogr.UseExceptions()
        ds = ogr.Open(str(shp))
        lyr = ds.GetLayer(0)
        defn = lyr.GetLayerDefn()
        lyr.SetIgnoredFields([defn.GetFieldDefn(i).GetName() for i in range(defn.GetFieldCount())])
        out = set()
        for box in GeoParquet.bboxes(n):
            lyr.SetSpatialFilterRect(*box)
            out.update(f.GetFID() for f in lyr)
        lyr = ds = None
        return frozenset(out)

    @staticmethod
    def bbox_need(path: Path, n: int) -> int:
        """The bytes a read of n of GeoParquet's boxes needs: see `meta`.

        Args:
            path: The fixture's directory.
            n: The number of boxes.

        Returns:
            The bytes.

        Raises:
            ValueError: If the `.qix` does not give a feature GDAL's spatial filter finds.
        """
        import numpy as np

        files = {e: path / f"{path.name}.{e}" for e in ("shp", "shx", "dbf", "prj", "cpg", "qix")}
        size = {e: f.stat().st_size if f.exists() else 0 for e, f in files.items()}
        found = Shapefile.found(files["shp"], n)
        with open(files["dbf"], "rb") as f:
            header, row = struct.unpack("<HH", os.pread(f.fileno(), 4, 8))
        need = size["prj"] + size["cpg"] + header + row * len(found)
        if not files["qix"].exists():
            return need + size["shp"]
        shapes, nodes = Shapefile.quadtree(files["qix"], GeoParquet.bboxes(n))
        if not found <= shapes:
            raise ValueError(f"{path.name}: the .qix does not give {len(found - shapes)} of the features found")
        # A record's content length in 16-bit words, after its offset (big-endian, as the header's).
        words = np.fromfile(files["shx"], ">i4", offset=100)[1::2]
        records = sum(8 + 2 * int(words[i]) for i in shapes)  # a record's header and content
        # The .qix header (16 bytes) and nodes; the .shx header (100) and an entry (8) per shape;
        # the .shp header (100) and the shapes' records.
        return need + 16 + nodes + 100 + 8 * len(shapes) + 100 + records

    @staticmethod
    @functools.cache
    def meta(path: Path, access: str) -> dict | None:
        """What a read of a fixture needs, from its `.shx`, `.dbf` header and `.qix`.

        The `.prj` and `.cpg`, then: a whole or column read, the `.shp` and `.dbf` (a `.dbf` row
        holds its fields together); a bbox read, the `.dbf` header and the rows of the features
        found, and without a `.qix` the whole `.shp`, with one the quadtree nodes the search reads
        and the headers, `.shx` entries and `.shp` records of the shapes it gives. As in the other
        formats, a node or feature that several of `bbox16`'s boxes touch counts once. A bbox
        read's count runs GDAL's spatial filter in a fresh process, as a worker inherits the
        runner's peak memory; it is cached, as both sources and every thread count ask again.

        Args:
            path: The fixture's directory.
            access: The access pattern.

        Returns:
            `need_bytes`.

        Raises:
            ValueError: If the `.qix` does not give a feature GDAL's spatial filter finds.
        """
        n = {"bbox": 1, "bbox16": 16, "threads4": 16}.get(access, 0)
        if n:
            return {"need_bytes": _spawned(Shapefile.bbox_need, path, n)}
        sidecars = [path / f"{path.name}.{e}" for e in ("prj", "cpg")]
        need = sum(f.stat().st_size for f in sidecars if f.exists())
        return {"need_bytes": need + sum((path / f"{path.name}.{e}").stat().st_size for e in ("shp", "dbf"))}

    @staticmethod
    def reader(tool: str, access: str, meta: dict):
        """How a tool reads a fixture in an access pattern.

        Args:
            tool: `terrio` or `gdal`.
            access: The access pattern.
            meta: What `meta` returned for the fixture.

        Returns:
            `(open, items, check, warm)`: `open(path)` opens the source, each item reads one part of
            it, `check` turns an item's result into `(sum, count)` after the timed read, and `warm` is the
            open and read of the warm-up file.
        """

        def shp(p):
            return f"{p}/{p.rsplit('/', 1)[-1]}.shp"  # the fixture directory's shapefile

        if tool == "terrio":
            import pyarrow as pa
            import terrio

            open_ = shp  # nothing is held between reads

            def read(p, bbox=None, columns=None):
                if bbox is not None:
                    return pa.table(terrio.open_vector(p, bbox=bbox).layers[0])
                return pa.table(terrio.open_stream(p, columns=columns))
        else:
            def open_(p):
                return _vsi(shp(p))

            def read(p, **kw):
                return gdal_read_arrow(p, **kw)

        boxes = GeoParquet.bboxes({"bbox": 1, "bbox16": 16, "threads4": 16}.get(access, 0))
        if boxes:
            items = [lambda p, b=b: read(p, bbox=b) for b in boxes]
        elif access == "columns":
            items = [lambda p: read(p, columns=GeoParquet.COLUMNS)]
        else:
            items = [lambda p: read(p)]
        warm = (open_, lambda p: read(p))
        return open_, items, table_checksum, warm


FORMATS["shapefile"] = Shapefile
PATHS["shapefile"] = [
    "crates/terrio/src/drivers/vector/shapefile*",
    "crates/terrio/src/drivers/vector/mod.rs",  # the eager read of the bbox reads
    "crates/terrio/src/dataset.rs",
    "python/src/ops.rs",  # `terrio.open_vector`
    "crates/terrio/src/stream/*",
    "crates/terrio/src/arrow.rs",
    "python/src/stream.rs",
    "python/src/vector.rs",
    "python/src/arrow.rs",
]


# =============================================================================================
# GeoJSON, GeoJSON text sequences and CSV


class GeoJson:
    """GeoJSON files (by geometry) and their whole reads; the base of `GeoJsonSeq` and `Csv`.

    Text formats have no index and no columnar layout: every read parses the whole file, so the
    reads are of every feature, through terrio's streamed reader (`open_stream`) and its eager one
    (`open_vector`), and of two columns. GDAL reads all three with pyogrio's `read_arrow`. Over
    HTTP, terrio's `open_stream` downloads the file once to a temporary file and streams it from
    there, where `open_vector` reads the document whole. Reference: GDAL 3.13.3.
    """

    DRIVER, EXT = "GeoJSON", ".geojson"
    # name: (geometry, rows); the first features of GeoParquet's sources, fewer than the binary
    # formats' as text is about three times larger.
    FIXTURES = {"poly": ("polygon", 100_000), "point": ("point", 500_000), "line": ("line", 100_000)}
    # Every column through the stream; the geometry and two attributes; every column, eagerly.
    ACCESS = ["full", "columns", "eager"]
    LCO: list[str] = []
    OPEN: dict[str, str] = {}  # GDAL's open options

    @classmethod
    def axes(cls, name: str) -> dict:
        """The values of the matrix's axes for a fixture.

        Args:
            name: The fixture's name.

        Returns:
            Its `codec`, `dtype` and `layout`.
        """
        geom, rows = cls.FIXTURES[name]
        return {"codec": cls.DRIVER, "dtype": geom, "layout": str(rows)}

    @classmethod
    def make(cls, out: Path) -> None:
        """Writes the format's fixtures that are not there yet, and its warm-up file.

        Args:
            out: The directory of the format's fixtures.
        """
        from osgeo import gdal

        gdal.UseExceptions()
        sources = GeoParquet.sources(out)

        def write(tmp, geom, rows):
            gdal.VectorTranslate(str(tmp), str(sources[geom]), format=cls.DRIVER, layerCreationOptions=cls.LCO, limit=rows)

        for name, (geom, rows) in cls.FIXTURES.items():
            path = out / f"{name}{cls.EXT}"
            if path.exists():
                continue
            publish(path, lambda tmp: write(tmp, geom, rows))
            print(f"{path.name}: {path.stat().st_size >> 20} MB", flush=True)
        publish(out / f"_warmup{cls.EXT}", lambda tmp: write(tmp, "point", 100))

    @staticmethod
    def meta(path: Path, access: str) -> dict:
        """What a read of a fixture needs: the whole file, as text has no index.

        Args:
            path: The fixture.
            access: The access pattern.

        Returns:
            `need_bytes`.
        """
        return {"need_bytes": path.stat().st_size}

    @classmethod
    def reader(cls, tool: str, access: str, meta: dict):
        """How a tool reads a fixture in an access pattern.

        Args:
            tool: `terrio` or `gdal`.
            access: The access pattern.
            meta: What `meta` returned for the fixture.

        Returns:
            `(open, items, check, warm)`: `open(path)` opens the source, each item reads one part of
            it, `check` turns an item's result into `(sum, count)` after the timed read, and `warm` is the
            open and read of the warm-up file.
        """
        if tool == "terrio":
            import pyarrow as pa
            import terrio

            def open_(p):
                return p  # nothing is held between reads

            def read(p, columns=None):
                if access == "eager":
                    return pa.table(terrio.open_vector(p).layers[0])
                return pa.table(terrio.open_stream(p, columns=columns))
        else:
            def open_(p):
                return _vsi(p)

            def read(p, **kw):
                return gdal_read_arrow(p, **cls.OPEN, **kw)

        items = [lambda p: read(p, columns=GeoParquet.COLUMNS)] if access == "columns" else [lambda p: read(p)]
        warm = (open_, lambda p: read(p))
        return open_, items, table_checksum, warm


class GeoJsonSeq(GeoJson):
    """GeoJSON text sequences, as `GeoJson`'s. GDAL (3.13.3) writes them in WGS 84, so these
    fixtures are in longitude and latitude where the others keep the sources' UTM coordinates.
    """

    DRIVER, EXT = "GeoJSONSeq", ".geojsonl"


class Csv(GeoJson):
    """CSV files with a `WKT` geometry column, as `GeoJson`'s.

    Both read the `WKT` column as the geometry and keep it as a text column, and detect the other
    columns' types from their values (`AUTODETECT_TYPE=YES`, terrio's default, given to GDAL).
    GDAL 3.13.3 detects them from the first megabyte (`AUTODETECT_SIZE_LIMIT`), terrio from the
    whole file, in a pass of its own: that pass is part of terrio's time.
    """

    DRIVER, EXT = "CSV", ".csv"
    LCO = ["GEOMETRY=AS_WKT"]
    OPEN = {"AUTODETECT_TYPE": "YES"}


FORMATS["geojson"], FORMATS["geojsonseq"], FORMATS["csv"] = GeoJson, GeoJsonSeq, Csv
PATHS["geojson"] = [
    "crates/terrio/src/drivers/vector/geojson*",
    "crates/terrio/src/drivers/vector/mod.rs",  # the eager read
    "crates/terrio/src/dataset.rs",  # `open_vector`, and `open_stream` of a URL
    "crates/terrio/src/stream/*",
    "crates/terrio/src/arrow.rs",
    "python/src/ops.rs",  # `terrio.open_vector`
    "python/src/stream.rs",
    "python/src/vector.rs",
    "python/src/arrow.rs",
]
PATHS["geojsonseq"] = PATHS["geojson"]
# `wkt.rs` is also used by WKT-encoded Arrow geometry, memory and XLSX reads, but only the CSV
# fixture carries WKT; the other formats' fixtures are WKB, so a WKT change selects CSV alone.
PATHS["csv"] = ["crates/terrio/src/drivers/vector/csv.rs", "crates/terrio/src/drivers/vector/wkt.rs"] + PATHS["geojson"][1:]


# =============================================================================================
# GeoTIFF, COG, GeoParquet, FlatGeobuf and GeoPackage writes


def _writes_dir(parent: Path) -> Path:
    """This run's write outputs, emptied for each case and removed when the run ends.

    Args:
        parent: The fixture directory.

    Returns:
        The empty directory.
    """
    import atexit
    import shutil

    out = parent / f".writes-{os.getpid()}"
    if not out.exists():
        atexit.register(shutil.rmtree, out, True)
    shutil.rmtree(out, ignore_errors=True)
    out.mkdir()
    return out


class SpawnTimeout(TimeoutError):
    """`_spawned`'s wait expired: told apart from a `TimeoutError` the function raises itself."""


def _spawned(fn, *args, timeout: float | None = None):
    """Runs a function in a fresh process: without `VmHWM`, a worker's peak memory is
    `ru_maxrss`, which can include the runner's, and a reference write would raise it.

    Args:
        fn: A module-level function or a class's classmethod (both pickle by name).
        *args: Its arguments.
        timeout: Seconds to wait, then kill the process and raise `SpawnTimeout`; no limit by default.

    Returns:
        What it returns.
    """
    import multiprocessing
    from concurrent.futures import ProcessPoolExecutor
    from concurrent.futures import TimeoutError as FutureTimeout  # the builtin's alias from Python 3.11 only

    with ProcessPoolExecutor(1, mp_context=multiprocessing.get_context("spawn")) as pool:
        future = pool.submit(fn, *args)
        try:
            return future.result(timeout=timeout)
        except FutureTimeout:
            if future.done():  # finished at the deadline: its result, or its own error
                return future.result()
            for proc in list(pool._processes.values()):  # the executor has no public kill
                proc.kill()
            raise SpawnTimeout(f"over {timeout:g} s") from None


class GeoTiffWrite:
    """COG and GeoTIFF writes of the GeoTIFF fixtures, by codec, predictor, tile size, overviews and threads.

    A case writes a lossless fixture, loaded in memory before the timed write, to a new file on
    local disk: the time is the write call's. GDAL writes the reference output once, untimed, when
    the case starts. After each terrio sample, GDAL reads terrio's output and the reference and
    compares them: size, georeferencing, CRS, types, nodata, color interpretation, mask flags,
    overview count and every pixel of every band and overview level, exactly (JPEG: within
    `JPEG_TOL`). Each output is deleted after its sample.

    `--source s3` writes each output to the harness's S3 server (`WRITE_BUCKET`, path-style, dummy
    keys, the round-trip time of `--latency-ms`), through terrio's `s3://` path and GDAL's `/vsis3/`
    (with `CPL_VSIL_USE_TEMP_FILE_FOR_RANDOM_WRITE=YES`, which a GeoTIFF or COG needs). The sample's
    requests and the bytes of their bodies are those the server saw from the timed write on; the
    comparison reads the object as the server stored it.
    """

    DIR = "geotiff"  # the sources are the GeoTIFF fixtures
    SOURCES = ["local", "s3"]  # `s3` on request only (`DEFAULT_SOURCES`)
    DEFAULT_SOURCES = ["local"]
    S3_WRITES = True  # `--source s3` writes to the harness's store (`WRITE_BUCKET`)
    EXT = ".tif"
    # name: (source fixture, compress, predictor, block, interleave, photometric)
    FIXTURES = {
        "u8_none_t512": ("u8_none", "NONE", 1, 512, "BAND", None),
        "u8_rgb_deflate_p2_t512": ("u8_rgb_deflate_band", "DEFLATE", 2, 512, "PIXEL", None),
        "u8_rgb_jpeg_rgb_t512": ("u8_rgb_deflate_band", "JPEG", 1, 512, "PIXEL", "RGB"),  # GTiff only
        "u8_rgb_jpeg_ycbcr_t512": ("u8_rgb_deflate_band", "JPEG", 1, 512, "PIXEL", "YCBCR"),
        "u8_rgb_jxl_t512": ("u8_rgb_deflate_band", "JXL", 1, 512, "PIXEL", None),
        "u16_deflate_p2_t512": ("u16_deflate_p2", "DEFLATE", 2, 512, "BAND", None),
        "u16_deflate_p2_t256": ("u16_deflate_p2", "DEFLATE", 2, 256, "BAND", None),
        "u16_jxl_t256": ("u16_deflate_p2", "JXL", 1, 256, "BAND", None),
        "u16_lzw_p2_t512": ("u16_deflate_p2", "LZW", 2, 512, "BAND", None),
        "u16_zstd_p2_t512": ("u16_deflate_p2", "ZSTD", 2, 512, "BAND", None),
        "u16_12b_zstd_p2_band_t256": ("u16_12b_zstd_band", "ZSTD", 2, 256, "BAND", None),
        "f32_deflate_p3_t512": ("f32_none", "DEFLATE", 3, 512, "BAND", None),
        "f32_lzw_p3_t512": ("f32_none", "LZW", 3, 512, "BAND", None),
        "f32_zstd_p3_t512": ("f32_none", "ZSTD", 3, 512, "BAND", None),
    }
    # A COG with average overviews; without overviews; a tiled GeoTIFF without overviews; the COG
    # with one thread (RAYON_NUM_THREADS and GDAL_NUM_THREADS 1).
    ACCESS = ["cog", "cog_no_overviews", "gtiff", "cog_threads1"]
    COMPARES_OUTPUT = True  # `check` compares the written file with GDAL's: the worker hashes no values
    # The largest difference of a JPEG value from GDAL's within tolerance: the largest measured
    # between terrio's and GDAL's RGB JPEG of `u8_rgb_deflate_band` (1.3% of the values differ,
    # by 0.07 on average; both outputs' mean error against the source is 6.43).
    JPEG_TOL = 24

    @staticmethod
    def axes(name: str) -> dict:
        """The values of the matrix's axes for a case.

        Args:
            name: The case's name.

        Returns:
            Its `codec`, `dtype` and `layout`.
        """
        src, comp, pred, block, interleave, photometric = GeoTiffWrite.FIXTURES[name]
        dtype, bands = GeoTiff.FIXTURES[src][:2]
        return {
            "codec": comp + (f"+p{pred}" if pred > 1 else "") + (f"/{photometric.lower()}" if photometric else ""),
            "dtype": dtype,
            "layout": f"tile {block}/{interleave.lower()}/{bands}b",
        }

    @staticmethod
    def make(out: Path) -> None:
        """Writes the GeoTIFF fixtures the writes start from.

        Args:
            out: The directory of the GeoTIFF fixtures.
        """
        GeoTiff.make(out)

    @staticmethod
    def options(name: str, access: str) -> tuple[str, dict]:
        """The driver and creation options of a case, the same for terrio and GDAL.

        Args:
            name: The case's name.
            access: The access pattern: the kind of output.

        Returns:
            `(driver, options)`.
        """
        _, comp, pred, block, interleave, photometric = GeoTiffWrite.FIXTURES[name]
        o = {"COMPRESS": comp, "INTERLEAVE": interleave}
        if pred > 1:
            o["PREDICTOR"] = str(pred)
        if photometric:
            o["PHOTOMETRIC"] = photometric
        if comp == "ZSTD":
            # Level 1: this build of terrio writes any level above 4 at level 4, which is not GDAL's
            # default 9; at level 1 both write files of the same size.
            o["ZSTD_LEVEL"] = "1"
        if access == "gtiff":
            return "GTiff", {**o, "TILED": "YES", "BLOCKXSIZE": str(block), "BLOCKYSIZE": str(block)}
        overviews = "NONE" if access == "cog_no_overviews" else "IGNORE_EXISTING"
        return "COG", {**o, "BLOCKSIZE": str(block), "OVERVIEW_RESAMPLING": "AVERAGE", "OVERVIEWS": overviews}

    @staticmethod
    def gdal_write(ds, dst: Path, driver: str, options: dict) -> None:
        """Writes a dataset with GDAL, with `GDAL_NUM_THREADS` threads.

        Args:
            ds: The GDAL dataset.
            dst: The output path.
            driver: `COG` or `GTiff`.
            options: The creation options.
        """
        from osgeo import gdal

        # GDAL's COG driver has no PHOTOMETRIC option: it writes 3-band JPEG as YCbCr itself. Its
        # ZSTD level is LEVEL.
        cog = {"PHOTOMETRIC": None, "ZSTD_LEVEL": "LEVEL"} if driver == "COG" else {}
        co = [f"{cog.get(k, k)}={v}" for k, v in options.items() if cog.get(k, k)]
        gdal.Translate(str(dst), ds, format=driver, creationOptions=[*co, f"NUM_THREADS={os.environ.get('GDAL_NUM_THREADS', '1')}"])

    @classmethod
    def reference(cls, src: str, ref: str, driver: str, options: dict) -> tuple[int, int]:
        """Writes GDAL's reference output of a case.

        Args:
            src: The source fixture.
            ref: The output path.
            driver: `COG` or `GTiff`.
            options: The creation options.

        Returns:
            `(n, raw)`: the output's values, every overview level included, and the source's
            uncompressed size in bytes.
        """
        from osgeo import gdal

        gdal.UseExceptions()
        source = gdal.Open(src)
        cls.gdal_write(source, Path(ref), driver, options)
        r = gdal.Open(ref)
        n = sum(
            o.XSize * o.YSize
            for b in range(1, r.RasterCount + 1)
            for o in [r.GetRasterBand(b), *(r.GetRasterBand(b).GetOverview(i) for i in range(r.GetRasterBand(b).GetOverviewCount()))]
        )
        b1 = source.GetRasterBand(1)
        return n, source.RasterXSize * source.RasterYSize * source.RasterCount * gdal.GetDataTypeSize(b1.DataType) // 8

    @staticmethod
    def meta(path: Path, access: str) -> dict | None:
        """Writes GDAL's reference output of a case, untimed and in a fresh process, and what the samples need.

        Args:
            path: The case's path in the fixture directory (not a file).
            access: The access pattern.

        Returns:
            The source, driver, options, output directory and reference output; `need_bytes`, the
            source's uncompressed size; or `None` when the case does not apply (RGB JPEG is
            GeoTIFF only: GDAL's COG driver writes YCbCr JPEG).
        """
        src, comp, *_, photometric = GeoTiffWrite.FIXTURES[path.stem]
        if photometric == "RGB" and access != "gtiff":
            return None
        out = _writes_dir(path.parent)
        driver, options = GeoTiffWrite.options(path.stem, access)
        ref = out / "gdal-reference.tif"
        n, raw = _spawned(GeoTiffWrite.reference, str(path.with_name(src + ".tif")), str(ref), driver, options)
        return {
            "src": str(path.with_name(src + ".tif")), "out": str(out), "ref": str(ref), "driver": driver, "options": options,
            "n": n, "need_bytes": raw, "gdal_out_bytes": ref.stat().st_size, "tol": GeoTiffWrite.JPEG_TOL if comp == "JPEG" else 0,
        }

    @staticmethod
    def levels(band) -> list:
        """A band and its overviews.

        Args:
            band: A GDAL band.

        Returns:
            The band, then each overview.
        """
        return [band, *(band.GetOverview(i) for i in range(band.GetOverviewCount()))]

    @staticmethod
    def grid_mismatch(a, b) -> str | None:
        """How two GDAL datasets' grids differ: size, band count, overview sizes.

        Args:
            a: terrio's output.
            b: GDAL's output.

        Returns:
            The first difference, or `None`.
        """
        if (a.RasterXSize, a.RasterYSize, a.RasterCount) != (b.RasterXSize, b.RasterYSize, b.RasterCount):
            return f"size {a.RasterXSize}x{a.RasterYSize}x{a.RasterCount} vs GDAL's {b.RasterXSize}x{b.RasterYSize}x{b.RasterCount}"
        for i in range(1, a.RasterCount + 1):
            x, y = ([(o.XSize, o.YSize) for o in GeoTiffWrite.levels(ds.GetRasterBand(i))] for ds in (a, b))
            if x != y:
                return f"band {i} overview sizes {x} vs GDAL's {y}"
        return None

    @staticmethod
    def metadata_mismatch(a, b) -> str | None:
        """How two GDAL datasets' metadata differ: georeferencing, CRS, types, colour interpretation,
        mask flags, nodata.

        Args:
            a: terrio's output.
            b: GDAL's output.

        Returns:
            The first difference, or `None`.
        """
        import numpy as np
        from benchmark_validation import same_crs, same_number
        from osgeo import gdal

        if not np.allclose(a.GetGeoTransform(), b.GetGeoTransform(), rtol=1e-12, atol=1e-8):
            return f"geotransform {a.GetGeoTransform()} vs GDAL's {b.GetGeoTransform()}"
        if not same_crs(a.GetSpatialRef(), b.GetSpatialRef()):
            return "CRS differs"
        for i in range(1, a.RasterCount + 1):
            x, y = a.GetRasterBand(i), b.GetRasterBand(i)
            for what, f in (
                ("type", lambda z: gdal.GetDataTypeName(z.DataType)),
                ("color interpretation", lambda z: gdal.GetColorInterpretationName(z.GetColorInterpretation())),
                ("mask flags", lambda z: z.GetMaskFlags()),
            ):
                if f(x) != f(y):
                    return f"band {i} {what} {f(x)} vs GDAL's {f(y)}"
            if not same_number(x.GetNoDataValue(), y.GetNoDataValue()):
                return f"band {i} nodata {x.GetNoDataValue()} vs GDAL's {y.GetNoDataValue()}"
        return None

    @staticmethod
    def compare(path: Path, ref: Path, tol: float) -> dict:
        """Compares an output with GDAL's, both read by GDAL.

        Args:
            path: terrio's output.
            ref: GDAL's output.
            tol: The largest absolute difference of a pixel within tolerance (0: exact).

        Returns:
            `tol`, `n` (values compared), `differing`, `beyond_tol`, `max_diff`, `sum_diff` (of the
            finite differences) and `mismatch`: what differs other than pixels, or `None`. NaNs
            equal NaNs. Pixels are compared unless the grids or overview sizes differ.
        """
        import numpy as np
        from osgeo import gdal

        gdal.UseExceptions()
        a, b = gdal.Open(str(path)), gdal.Open(str(ref))
        c = {"tol": tol, "n": 0, "differing": 0, "beyond_tol": 0, "max_diff": 0.0, "sum_diff": 0.0, "mismatch": None}
        levels = GeoTiffWrite.levels
        c["mismatch"] = GeoTiffWrite.grid_mismatch(a, b)
        if c["mismatch"]:
            return c  # no pixel to compare
        c["mismatch"] = GeoTiffWrite.metadata_mismatch(a, b)  # the pixels are compared all the same
        for i in range(1, a.RasterCount + 1):
            for x, y in zip(levels(a.GetRasterBand(i)), levels(b.GetRasterBand(i)), strict=True):
                xa, ya = x.ReadAsArray().astype("float64"), y.ReadAsArray().astype("float64")
                d = np.abs(xa - ya)
                d[(xa == ya) | (np.isnan(xa) & np.isnan(ya))] = 0  # equal values, infinities included
                d[np.isnan(d)] = np.inf  # NaN against a number
                c["n"] += d.size
                c["differing"] += int(np.count_nonzero(d))
                c["beyond_tol"] += int(np.count_nonzero(d > tol))
                c["max_diff"] = max(c["max_diff"], float(d.max()))
                c["sum_diff"] += float(d[np.isfinite(d)].sum())
        return c

    @staticmethod
    def terrio_write(r, dst: Path, driver: str, options: dict) -> None:
        """Writes a raster with terrio.

        Args:
            r: The `terrio.Raster`.
            dst: The output path.
            driver: `COG` or `GTiff`.
            options: The creation options.
        """
        import terrio

        terrio.write_raster(r, str(dst), driver=driver, options=options)

    @staticmethod
    def remove(dst: Path) -> None:
        """Deletes an output.

        Args:
            dst: The output, a file or (Zarr) a directory.
        """
        import shutil

        if dst.is_dir():
            shutil.rmtree(dst)
        else:
            dst.unlink()

    @classmethod
    def reader(cls, tool: str, access: str, meta: dict):
        """How a tool writes a case, in the shape of a read: the write is the timed item.

        The warm-up loads the source in memory, untimed, and writes a 256 x 256 crop of it with the
        case's options; `open` returns the loaded source.

        With `warm` in `meta`, the source is not loaded: the timed write reads it from its path, and
        the warm-up converts that small file.

        Args:
            tool: `terrio` or `gdal`.
            access: The access pattern.
            meta: What `meta` returned for the case.

        Returns:
            `(open, items, check, warm)`, as a format's `reader`. `check` returns `(values beyond
            tolerance, n, comparison)` for terrio's output, with its size and GDAL's, and `(0, n)`
            for GDAL's; it deletes the output.
        """
        if access.endswith("_threads1"):  # before either library starts its threads
            os.environ["RAYON_NUM_THREADS"] = os.environ["GDAL_NUM_THREADS"] = "1"
        out, driver, options = Path(meta["out"]), meta["driver"], meta["options"]
        if meta.get("remote"):  # a GeoTIFF or COG is written to a temporary file there and sent whole
            os.environ["CPL_VSIL_USE_TEMP_FILE_FOR_RANDOM_WRITE"] = "YES"  # whatever the user exported: GDAL needs it here

        def target(dst: Path) -> str | Path:
            """Where the tool writes an output: its path, or its object in the store the server keeps there."""
            if not meta.get("remote"):
                return dst
            return f"s3://{WRITE_BUCKET}/{dst.name}" if tool == "terrio" else f"/vsis3/{WRITE_BUCKET}/{dst.name}"

        if tool == "terrio":
            import terrio

            def load(p):
                return terrio.open_raster(p)

            def crop(r):
                return terrio.translate(r, srcwin=(0, 0, 256, 256))

            def write(r, dst):
                cls.terrio_write(r, dst, driver, options)
        else:
            from osgeo import gdal

            gdal.UseExceptions()

            def load(p):
                return gdal.Translate("", p, format="MEM")

            def crop(ds):
                return gdal.Translate("", ds, format="MEM", srcWin=[0, 0, 256, 256])

            def write(ds, dst):
                cls.gdal_write(ds, dst, driver, options)

        held = {}

        def warm_open(_):
            if "warm" in meta:
                held["src"] = meta["src"]
                return meta["warm"]
            held["src"] = load(meta["src"])
            return crop(held["src"])

        def warm_write(small):
            dst = out / f"warm-{os.getpid()}{cls.EXT}"
            write(small, target(dst))
            cls.remove(dst)

        def item(src):
            dst = out / f"{tool}-{os.getpid()}{cls.EXT}"
            write(src, target(dst))
            return dst

        def check(dst):
            try:
                if tool == "gdal":
                    return 0, meta["n"]
                c = cls.compare(dst, Path(meta["ref"]), meta["tol"])
                c.update(out_bytes=sum(f.stat().st_size for f in _files(dst)), gdal_out_bytes=meta["gdal_out_bytes"])
                return c["beyond_tol"] + bool(c["mismatch"]), meta["n"], c
            finally:
                cls.remove(dst)

        return lambda _: held["src"], [item], check, (warm_open, warm_write)


FORMATS["geotiff-write"] = GeoTiffWrite
PATHS["geotiff-write"] = [
    "crates/terrio/src/drivers/gtiff_write.rs",
    "crates/terrio/src/drivers/tiff_lzw.rs",
    "crates/terrio/src/drivers/jxl_encoder/*",
    "crates/terrio/src/cog.rs",
    "crates/terrio/src/tiff_*",
    "crates/terrio/src/deflate_compress.rs",
    "crates/terrio/src/jpeg/*",
    "crates/terrio/src/drivers/gdal_overview.rs",
    "python/src/ops.rs",
    "python/src/raster.rs",
]


class ZarrWrite(GeoTiffWrite):
    """Zarr v2 and v3 writes of the GeoTIFF fixtures, by codec, data type and band count.

    Timed and compared as `GeoTiffWrite`'s cases, with `driver="Zarr"` and GDAL's Zarr driver;
    neither writer is given a chunk size, and both write 256 x 256 chunks (one band per chunk).
    terrio's Zarr writer is given its codec as `compress` (it also reads `COMPRESS` in `options`)
    and writes ZSTD at level 1, so GDAL is given `ZSTD_LEVEL=1` (its default is 13); ZLIB and GZIP
    are level 6 in both, given to GDAL as `ZLIB_LEVEL` and `GZIP_LEVEL`. GDAL writes ZLIB and LZ4 in
    Zarr v2 only. BLOSC (GDAL's defaults, or `BLOSC_CNAME`/`BLOSC_SHUFFLE` in `EXTRA`), LZ4 and a
    `BLOCKSIZE` are given to both writers as GDAL's creation options. GDAL 3.13.3 has no sharding
    option, so sharded writes are not measured. terrio's Blosc, LZ4HC and BloscLZ streams are its own
    encoders': the codecs and chunk shape are compared, the bytes written are only reported.
    GDAL's Zarr writer runs on one thread whatever `GDAL_NUM_THREADS` is; terrio compresses chunks
    on its thread pool, hence `v2_threads1`.

    Known differences GDAL 3.13.3 makes, worked around or reported: it keeps a multi-band array's
    CRS in a PAM sidecar it does not read back, so the reference is then compared through a VRT
    carrying the source's CRS; in Zarr v3 it writes an integer array without nodata with
    `"fill_value": null` (which the v3 specification does not allow, and GDAL warns of when it reads
    the file), where terrio writes 0, which GDAL reads as nodata: such v3 outputs differ by their
    mask flags and nodata (both write NaN for floats). Reference: GDAL 3.13.3.
    """

    EXT = ".zarr"
    # name: (source GeoTIFF fixture, compress)
    FIXTURES = {
        "u8_zstd": ("u8_none", "ZSTD"),
        "u16_none": ("u16_deflate_p2", "NONE"),
        "u16_zlib": ("u16_deflate_p2", "ZLIB"),
        "u16_gzip": ("u16_deflate_p2", "GZIP"),
        "u16_zstd": ("u16_deflate_p2", "ZSTD"),
        "u16_12b_zstd": ("u16_12b_zstd_band", "ZSTD"),
        "f32_gzip": ("f32_none", "GZIP"),
        "f32_zstd": ("f32_none", "ZSTD"),
        "u16_blosc": ("u16_deflate_p2", "BLOSC"),
        "u16_blosc_zstd_bit": ("u16_deflate_p2", "BLOSC"),
        "f32_blosc": ("f32_none", "BLOSC"),
        "u16_lz4": ("u16_deflate_p2", "LZ4"),
        "u16_zstd_chunk512": ("u16_deflate_p2", "ZSTD"),
    }
    # Creation options besides `FORMAT` and `COMPRESS`, by case.
    EXTRA = {
        "u16_blosc_zstd_bit": {"BLOSC_CNAME": "zstd", "BLOSC_SHUFFLE": "BIT"},
        "u16_zstd_chunk512": {"BLOCKSIZE": "512,512"},
    }
    # Zarr v2, v3, and v2 with one thread (RAYON_NUM_THREADS and GDAL_NUM_THREADS 1).
    ACCESS = ["v2", "v3", "v2_threads1"]

    @staticmethod
    def axes(name: str) -> dict:
        """The values of the matrix's axes for a case.

        Args:
            name: The case's name.

        Returns:
            Its `codec`, `dtype` and `layout`.
        """
        src, comp = ZarrWrite.FIXTURES[name]
        dtype, bands = GeoTiff.FIXTURES[src][:2]
        chunk = ZarrWrite.EXTRA.get(name, {}).get("BLOCKSIZE", "256,256").split(",")[0]
        return {"codec": comp, "dtype": dtype, "layout": f"chunk {chunk}/{bands}b"}

    @staticmethod
    def options(name: str, access: str) -> tuple[str, dict]:
        """The driver and creation options of a case, as GDAL takes them.

        Args:
            name: The case's name.
            access: The access pattern: the Zarr version.

        Returns:
            `("Zarr", options)`.
        """
        comp = ZarrWrite.FIXTURES[name][1]
        o = {"FORMAT": {"v2": "ZARR_V2", "v3": "ZARR_V3", "v2_threads1": "ZARR_V2"}[access], "COMPRESS": comp}
        level = {"ZSTD": "1", "ZLIB": "6", "GZIP": "6"}.get(comp)  # terrio's levels
        if level:
            o[f"{comp}_LEVEL"] = level
        o.update(ZarrWrite.EXTRA.get(name, {}))
        return "Zarr", o

    @staticmethod
    def gdal_write(ds, dst: Path, driver: str, options: dict) -> None:
        """Writes a dataset with GDAL's Zarr driver.

        Args:
            ds: The GDAL dataset.
            dst: The output path.
            driver: `Zarr`.
            options: The creation options.
        """
        from osgeo import gdal

        gdal.Translate(str(dst), ds, format=driver, creationOptions=[f"{k}={v}" for k, v in options.items()])

    @staticmethod
    def terrio_write(r, dst: Path, driver: str, options: dict) -> None:
        """Writes a raster with terrio: the codec as `compress`, the version as `FORMAT`.

        Args:
            r: The `terrio.Raster`.
            dst: The output path.
            driver: `Zarr`.
            options: The creation options, as GDAL takes them.
        """
        import terrio

        extra = {k: v for k, v in options.items() if k not in ("COMPRESS", "FORMAT") and not k.endswith("_LEVEL")}
        terrio.write_raster(r, str(dst), driver=driver, compress=options["COMPRESS"], options={"FORMAT": options["FORMAT"], **extra})

    @classmethod
    def reference(cls, src: str, ref: str, driver: str, options: dict) -> tuple[int, int]:
        """Writes GDAL's reference output of a case, and a VRT giving it the source's CRS when it has none.

        Args:
            src: The source fixture.
            ref: The output path; the VRT is `ref` + `.vrt`.
            driver: `Zarr`.
            options: The creation options.

        Returns:
            As `GeoTiffWrite.reference`.
        """
        from osgeo import gdal

        out = super().reference(src, ref, driver, options)
        if gdal.Open(ref).GetSpatialRef() is None:  # a multi-band array: see the class
            gdal.Translate(ref + ".vrt", ref, format="VRT", outputSRS=gdal.Open(src).GetProjection())
        return out

    @staticmethod
    def codecs(store: Path) -> list:
        """The chunk shape and codecs of a store's raster array (not its X and Y arrays).

        Args:
            store: A Zarr v2 or v3 store.

        Returns:
            `("chunks", shape)`, then Zarr v2's `compressor`, or Zarr v3's `codecs`, in order, as
            `(name, level)` pairs, or for Blosc `(name, clevel, cname, shuffle number, blocksize)`.

        Raises:
            ValueError: The store holds no array, or more than one, of two or more dimensions.
        """
        metas = [json.loads(p.read_text()) for p in sorted([*store.glob("*/.zarray"), *store.glob("*/zarr.json")])]
        rasters = [m for m in metas if len(m.get("shape", [])) >= 2]
        if len(rasters) != 1:
            raise ValueError(f"{store}: {len(rasters)} raster arrays, one expected")
        m = rasters[0]

        def one(name, c):
            if name == "blosc":  # the shuffle as a number (GDAL writes the option's text in v2)
                shuffle = c.get("shuffle")
                shuffle = {"NONE": 0, "BYTE": 1, "BIT": 2, "noshuffle": 0, "shuffle": 1, "bitshuffle": 2}.get(shuffle, shuffle)
                return (name, c.get("clevel"), c.get("cname"), shuffle, c.get("blocksize"))
            return (name, c.get("level", c.get("acceleration")))

        chunks = m["chunks"] if "chunks" in m else m["chunk_grid"]["configuration"]["chunk_shape"]
        if "codecs" in m:
            return [("chunks", chunks)] + [one(c["name"], c.get("configuration", {})) for c in m["codecs"]]
        c = m.get("compressor")
        return [("chunks", chunks)] + ([one(c["id"], c)] if c else [])

    @classmethod
    def compare(cls, path: Path, ref: Path, tol: float) -> dict:
        """Compares an output with GDAL's as `GeoTiffWrite.compare` does, and the codecs written.

        Equal pixels do not show the codec: an output written uncompressed reads the same.

        Args:
            path: terrio's output store.
            ref: GDAL's output store, or the VRT over it.
            tol: As `GeoTiffWrite.compare`'s.

        Returns:
            As `GeoTiffWrite.compare`, `mismatch` also naming codecs that differ.
        """
        c = super().compare(path, ref, tol)
        a, b = cls.codecs(path), cls.codecs(Path(str(ref).removesuffix(".vrt")))
        if a != b:
            c["mismatch"] = c["mismatch"] or f"codecs {a} vs GDAL's {b}"
        return c

    @staticmethod
    def meta(path: Path, access: str) -> dict | None:
        """Writes GDAL's reference output of a case, untimed and in a fresh process, and what the samples need.

        Args:
            path: The case's path in the fixture directory (not a store).
            access: The access pattern.

        Returns:
            As `GeoTiffWrite.meta`, the reference being its VRT when there is one; or `None` for
            ZLIB in Zarr v3.
        """
        src, comp = ZarrWrite.FIXTURES[path.stem]
        driver, options = ZarrWrite.options(path.stem, access)
        if comp in ("ZLIB", "LZ4") and options["FORMAT"] == "ZARR_V3":
            return None
        out = _writes_dir(path.parent)
        source = path.with_name(src + ".tif")
        ref = out / "gdal-reference.zarr"
        n, raw = _spawned(ZarrWrite.reference, str(source), str(ref), driver, options)
        vrt = Path(f"{ref}.vrt")
        return {
            "src": str(source), "out": str(out), "ref": str(vrt if vrt.exists() else ref), "driver": driver, "options": options,
            "n": n, "need_bytes": raw, "gdal_out_bytes": sum(f.stat().st_size for f in _files(ref)), "tol": 0,
        }


FORMATS["zarr-write"] = ZarrWrite
PATHS["zarr-write"] = [
    "crates/terrio/src/drivers/zarr.rs",
    "crates/terrio/src/drivers/mod.rs",  # `write_raster`'s dispatch to the Zarr writer
    "crates/terrio/src/memfs.rs",  # every chunk written
    "crates/terrio/src/drivers/common.rs",  # the CRS and geotransform written
    "crates/terrio/src/drivers/wkt.rs",  # `_CRS`'s WKT
    "crates/terrio/src/drivers/gtiff_write.rs",
    "python/src/ops.rs",
    "python/src/raster.rs",
]


class ZarrConvert(ZarrWrite):
    """Zarr v3 stores converted to stores of 512 x 512 chunks, file to file, by data type and by
    the source's chunk size: `terrio.convert` against `gdal.Translate`.

    A conversion reads its source a few rows at a time. The sources are wide, so that those rows
    are fewer than a large chunk's: a chunk read again for each of them shows in the time.
    """

    DIR = "zarr-convert"
    SOURCES = ["local"]
    S3_WRITES = False
    # name: (dtype, the side of the source's chunks)
    FIXTURES = {
        "f32_c512": ("float32", 512),
        "f32_c2048": ("float32", 2048),
        "u16_c512": ("uint16", 512),
        "u16_c2048": ("uint16", 2048),
    }
    SIZE = (16384, 4096)  # width and height: a square of terrain, repeated across
    ACCESS = ["none", "zstd"]  # the codec written

    @staticmethod
    def axes(name: str) -> dict:
        """The values of the matrix's axes for a fixture.

        Args:
            name: The fixture's name.

        Returns:
            Its `codec`, `dtype` and `layout`.
        """
        dtype, chunk = ZarrConvert.FIXTURES[name]
        return {"codec": "v3/zstd", "dtype": dtype, "layout": f"chunk {chunk} to 512/1b"}

    @staticmethod
    def make(out: Path) -> None:
        """Writes the source stores that are not there yet, and the warm-up store.

        Args:
            out: The directory of the format's fixtures.
        """
        import numpy as np
        from osgeo import gdal

        gdal.UseExceptions()

        def write(tmp, chunk, data):
            h, w = data.shape
            ds = gdal.GetDriverByName("MEM").Create("", w, h, 1, {"float32": gdal.GDT_Float32, "uint16": gdal.GDT_UInt16}[data.dtype.name])
            ds.SetGeoTransform((500000, 10, 0, 5000000, 0, -10))
            ds.SetProjection("EPSG:32631")
            ds.GetRasterBand(1).SetNoDataValue(0)  # without one, GDAL and terrio write integer arrays differently: see `ZarrWrite`
            ds.GetRasterBand(1).WriteArray(data)
            gdal.Translate(str(tmp), ds, format="Zarr", creationOptions=["FORMAT=ZARR_V3", "COMPRESS=ZSTD", "ZSTD_LEVEL=3", f"BLOCKSIZE={chunk},{chunk}"])

        publish(out / "_warmup.zarr", lambda tmp: write(tmp, 256, np.ones((256, 256), "float32")))
        width, height = ZarrConvert.SIZE
        for name, (dtype, chunk) in ZarrConvert.FIXTURES.items():
            path = out / f"{name}.zarr"
            if not path.exists():
                data = np.tile(terrain(np, height, 1, dtype)[0], width // height)
                publish(path, lambda tmp, chunk=chunk, data=data: write(tmp, chunk, data))
                print(f"{path.name}: {sum(f.stat().st_size for f in _files(path)) >> 20} MB", flush=True)

    @staticmethod
    def terrio_write(src: str, dst: Path, driver: str, options: dict) -> None:
        """Converts a store with terrio.

        Args:
            src: The source's path.
            dst: The output path.
            driver: `Zarr`.
            options: The creation options, as GDAL takes them.
        """
        import terrio

        # terrio writes ZSTD at level 1, the level GDAL is given.
        terrio.convert(src, str(dst), format=driver, options={k: v for k, v in options.items() if k != "ZSTD_LEVEL"})

    @staticmethod
    def meta(path: Path, access: str) -> dict:
        """Writes GDAL's reference output of a case, untimed and in a fresh process, and what the samples need.

        Args:
            path: The source store.
            access: The codec written.

        Returns:
            As `ZarrWrite.meta`, with the `warm` store; `need_bytes` is the source store's size.
        """
        options = {"FORMAT": "ZARR_V3", "COMPRESS": access.upper(), "BLOCKSIZE": "512,512", **({"ZSTD_LEVEL": "1"} if access == "zstd" else {})}
        out = _writes_dir(path.parent)
        ref = out / "gdal-reference.zarr"
        n, _ = _spawned(ZarrConvert.reference, str(path), str(ref), "Zarr", options)
        size = lambda store: sum(f.stat().st_size for f in _files(store))  # noqa: E731
        return {
            "src": str(path), "warm": str(path.with_name("_warmup.zarr")), "out": str(out), "ref": str(ref), "driver": "Zarr",
            "options": options, "n": n, "need_bytes": size(path), "gdal_out_bytes": size(ref), "tol": 0,
        }


FORMATS["zarr-convert"] = ZarrConvert
PATHS["zarr-convert"] = [
    "crates/terrio/src/drivers/zarr.rs",
    "crates/terrio/src/drivers/mod.rs",
    "crates/terrio/src/memfs.rs",
    "crates/terrio/src/ops/translate.rs",  # the blocks a conversion copies
    "crates/terrio/src/ops/strips.rs",  # its reader and writer at once
    "crates/terrio/src/cog.rs",  # the lazy raster it reads
    "python/src/ops.rs",
]


class GeoParquetWrite:
    """GeoParquet writes of the GeoParquet fixtures, one per geometry type.

    terrio writes WKB with a covering bbox column, Snappy compression and row groups of 65536
    rows, in the features' order, unless a case's `CASE_LCO` sets the `COMPRESSION`,
    `COMPRESSION_LEVEL` or `ROW_GROUP_SIZE` layer creation option (`ZSTD` is written with `zrip`
    in builds without terrio's `libzstd` feature). GDAL is given the same (`gdal.VectorTranslate`
    with `layerCreationOptions`). The time is the write call's, from
    the source loaded in memory beforehand (terrio's `open_vector`, a GDAL `MEM` copy). After each terrio sample, the
    output is compared with GDAL's reference: every feature's attributes and normalized geometry,
    field names and types and the CRS (`benchmark_validation.compare_vectors`), then the row and
    row group counts, columns, compression, geometry encoding and covering. An output whose bytes
    were compared already is not compared again.
    """

    DIR = "geoparquet"  # the sources are the GeoParquet fixtures
    SOURCES = ["local"]
    EXT = ".parquet"  # of the sources
    DRIVER = GDAL_FORMAT = "Parquet"  # terrio's and GDAL's driver names
    OUT = ".parquet"  # of the outputs
    FIXTURES = {  # name: source fixture
        "polygon_wkb_snappy_rg64k_bbox": "poly_wkb_rg64k_zstd_bbox_sorted",
        "point_wkb_snappy_rg64k_bbox": "point_wkb_rg64k_zstd_bbox_sorted",
        "line_wkb_snappy_rg64k_bbox": "line_wkb_rg64k_zstd_bbox_sorted",
        "polygon_wkb_gzip_rg64k_bbox": "poly_wkb_rg64k_zstd_bbox_sorted",
        "polygon_wkb_zstd_rg64k_bbox": "poly_wkb_rg64k_zstd_bbox_sorted",
        "polygon_wkb_none_rg64k_bbox": "poly_wkb_rg64k_zstd_bbox_sorted",
        "polygon_wkb_snappy_rg10k_bbox": "poly_wkb_rg64k_zstd_bbox_sorted",
    }
    CASE_LCO = {  # name: the layer creation options that differ from the defaults, for both writers
        "polygon_wkb_gzip_rg64k_bbox": ["COMPRESSION=GZIP"],
        "polygon_wkb_zstd_rg64k_bbox": ["COMPRESSION=ZSTD"],
        "polygon_wkb_none_rg64k_bbox": ["COMPRESSION=NONE"],
        "polygon_wkb_snappy_rg10k_bbox": ["ROW_GROUP_SIZE=10000"],
    }
    ACCESS = ["write"]
    COMPARES_OUTPUT = True  # `check` compares the written file with GDAL's: the worker hashes no values
    LCO = ["GEOMETRY_ENCODING=WKB", "WRITE_COVERING_BBOX=YES", "COMPRESSION=SNAPPY", "ROW_GROUP_SIZE=65536", "SORT_BY_BBOX=NO"]

    @classmethod
    def axes(cls, name: str) -> dict:
        """The values of the matrix's axes for a case.

        Args:
            name: The case's name.

        Returns:
            Its `codec`, `dtype` and `layout`.
        """
        lco = dict(o.split("=", 1) for o in cls.CASE_LCO.get(name, []))
        rows = lco.get("ROW_GROUP_SIZE", "65536")
        return {
            "codec": f"WKB/{lco.get('COMPRESSION', 'SNAPPY')}",
            "dtype": GeoParquet.FIXTURES[cls.FIXTURES[name]][0],
            "layout": f"rg {rows}/bbox/source order",
        }

    @staticmethod
    def make(out: Path) -> None:
        """Writes the GeoParquet fixtures the writes start from.

        Args:
            out: The directory of the GeoParquet fixtures.
        """
        GeoParquet.make(out)

    @classmethod
    def gdal_write(cls, ds, dst: Path, case_lco: tuple = ()) -> None:
        """Writes a vector dataset with GDAL, as terrio writes it.

        Args:
            ds: The GDAL dataset, or its path.
            dst: The output path.
            case_lco: The case's layer creation options, which replace the same names of `LCO`.
        """
        from osgeo import gdal

        gdal.UseExceptions()
        names = {o.split("=", 1)[0] for o in case_lco}
        lco = [o for o in cls.LCO if o.split("=", 1)[0] not in names] + list(case_lco)
        gdal.VectorTranslate(str(dst), ds, format=cls.GDAL_FORMAT, layerCreationOptions=lco)

    @classmethod
    def meta(cls, path: Path, access: str) -> dict:
        """Writes GDAL's reference output of a case, untimed and in a fresh process, and what the samples need.

        Args:
            path: The case's path in the fixture directory (not a file).
            access: The access pattern.

        Returns:
            The source, output directory and reference; `n`, the rows; `need_bytes`, the
            source's uncompressed size.
        """
        import pyarrow.parquet as pq

        src = path.with_name(cls.FIXTURES[path.stem] + cls.EXT)
        out = _writes_dir(path.parent)
        ref = out / f"gdal-reference{cls.OUT}"
        case_lco = tuple(cls.CASE_LCO.get(path.stem, []))
        _spawned(cls.gdal_write, str(src), ref, case_lco)
        md = pq.ParquetFile(src).metadata
        return {
            "case_lco": case_lco, "src": str(src), "out": str(out), "ref": str(ref), "n": md.num_rows, "gdal_out_bytes": ref.stat().st_size,
            "need_bytes": sum(md.row_group(g).total_byte_size for g in range(md.num_row_groups)),
        }

    @staticmethod
    def compare(path: Path, ref: Path) -> dict:
        """Compares an output with GDAL's.

        Args:
            path: terrio's output.
            ref: GDAL's output.

        Returns:
            The comparison, as `GeoTiffWrite.compare`'s: `n` features, and `mismatch`, the first
            difference, or `None`.
        """
        import pyarrow.parquet as pq
        from benchmark_validation import compare_vectors
        from osgeo import ogr

        a, b = pq.ParquetFile(path).metadata, pq.ParquetFile(ref).metadata
        mismatch = next(iter(compare_vectors(ogr.Open(str(path)), ogr.Open(str(ref)))), None)
        if mismatch and mismatch.startswith("vector validation "):  # the runner's GEOS or sort, not the output
            raise RuntimeError(mismatch)

        def geo(md):
            # A file without GeoParquet metadata differs from GDAL's rather than failing the check.
            return json.loads((md.metadata or {}).get(b"geo", b"{}")).get("columns", {}).get("geometry", {})

        for what, f in (
            ("rows", lambda md: md.num_rows),
            ("row groups", lambda md: md.num_row_groups),
            ("columns", lambda md: [md.schema.column(i).path for i in range(md.num_columns)]),
            ("compression", lambda md: sorted({md.row_group(0).column(i).compression for i in range(md.num_columns)})),
            ("geometry encoding", lambda md: geo(md).get("encoding")),
            ("covering", lambda md: geo(md).get("covering")),
        ):
            if mismatch is None and f(a) != f(b):
                mismatch = f"{what} {f(a)} vs GDAL's {f(b)}"
        return {"tol": 0, "n": a.num_rows, "differing": 0, "beyond_tol": 0, "max_diff": 0.0, "mismatch": mismatch}

    @classmethod
    def reader(cls, tool: str, access: str, meta: dict):
        """How a tool writes a case, in the shape of a read, as `GeoTiffWrite.reader`.

        Args:
            tool: `terrio` or `gdal`.
            access: The access pattern.
            meta: What `meta` returned for the case.

        Returns:
            `(open, items, check, warm)`; the warm-up writes the format's warm-up file.
        """
        import hashlib

        out = Path(meta["out"])
        if tool == "terrio":
            import terrio

            def load(p):
                return terrio.open_vector(p)

            def write(v, dst):
                options = dict(o.split("=", 1) for o in meta["case_lco"]) or None
                terrio.write_vector(v, str(dst), driver=cls.DRIVER, options=options)
        else:
            from osgeo import gdal

            gdal.UseExceptions()

            def load(p):
                return gdal.VectorTranslate("", p, format="MEM")

            def write(ds, dst):
                cls.gdal_write(ds, dst, meta["case_lco"])

        held = {}

        def warm_open(p):
            held["src"] = load(meta["src"])
            return load(p)

        def warm_write(small):
            dst = out / f"warm-{os.getpid()}{cls.OUT}"
            write(small, dst)
            dst.unlink()

        def item(src):
            dst = out / f"{tool}-{os.getpid()}{cls.OUT}"
            write(src, dst)
            return dst

        def check(dst):
            try:
                if tool == "gdal":
                    return 0, meta["n"]
                # the same bytes compare the same: once per case
                done = out / f"compared-{hashlib.sha256(dst.read_bytes()).hexdigest()}.json"
                if done.exists():
                    c = json.loads(done.read_text())
                else:
                    c = cls.compare(dst, Path(meta["ref"]))
                    done.write_text(json.dumps(c))
                c.update(out_bytes=dst.stat().st_size, gdal_out_bytes=meta["gdal_out_bytes"])
                return bool(c["mismatch"]), meta["n"], c
            finally:
                dst.unlink()

        return lambda _: held["src"], [item], check, (warm_open, warm_write)


FORMATS["geoparquet-write"] = GeoParquetWrite
PATHS["geoparquet-write"] = [
    "crates/terrio/src/drivers/vector/geoparquet.rs",
    "crates/terrio/src/drivers/vector/wkb.rs",
    "crates/terrio/src/drivers/vector/projjson.rs",
    "crates/terrio/src/parquet_metadata.rs",
    "python/src/ops.rs",
    "python/src/vector.rs",
]


class FlatGeobufWrite(GeoParquetWrite):
    """FlatGeobuf writes of the GeoParquet fixtures, one per geometry type, as `GeoParquetWrite`'s.

    terrio's FlatGeobuf writer takes no options: it writes a packed R-tree of node size 16, as
    GDAL does by default (`SPATIAL_INDEX=YES`). After each terrio sample, the output is compared
    with GDAL's reference: every feature's attributes and normalized geometry, field names and
    types and the CRS (`benchmark_validation.compare_vectors`, in any order: both writers sort the
    features along the index), then whether both have a spatial index and the same geometry column
    name (none in FlatGeobuf). Reference: GDAL 3.13.3.
    """

    DRIVER = GDAL_FORMAT = "FlatGeobuf"
    OUT = ".fgb"
    FIXTURES = {  # name: source fixture
        "polygon_index": "poly_wkb_rg64k_zstd_bbox_sorted",
        "point_index": "point_wkb_rg64k_zstd_bbox_sorted",
        "line_index": "line_wkb_rg64k_zstd_bbox_sorted",
    }
    LCO = ["SPATIAL_INDEX=YES"]

    @classmethod
    def axes(cls, name: str) -> dict:
        """The values of the matrix's axes for a case.

        Args:
            name: The case's name.

        Returns:
            Its `codec`, `dtype` and `layout`.
        """
        return {"codec": cls.DRIVER, "dtype": GeoParquet.FIXTURES[cls.FIXTURES[name]][0], "layout": "spatial index"}

    @staticmethod
    def compare(path: Path, ref: Path) -> dict:
        """Compares an output with GDAL's.

        Args:
            path: terrio's output.
            ref: GDAL's output.

        Returns:
            The comparison, as `GeoTiffWrite.compare`'s: `n` features, and `mismatch`, the first
            difference, or `None`.
        """
        from benchmark_validation import compare_vectors
        from osgeo import ogr

        ogr.UseExceptions()
        a, b = ogr.Open(str(path)), ogr.Open(str(ref))
        mismatch = next(iter(compare_vectors(a, b)), None)
        if mismatch and mismatch.startswith("vector validation "):  # the runner's GEOS or sort, not the output
            raise RuntimeError(mismatch)
        if a.GetLayerCount() == 0 or b.GetLayerCount() == 0:  # nothing to compare feature by feature
            mismatch = mismatch or f"{a.GetLayerCount()} layers vs GDAL's {b.GetLayerCount()}"
            return {"tol": 0, "n": 0, "differing": 0, "beyond_tol": 0, "max_diff": 0.0, "mismatch": mismatch}
        index = [ds.GetLayer(0).TestCapability(ogr.OLCFastSpatialFilter) for ds in (a, b)]
        if mismatch is None and index[0] != index[1]:
            mismatch = f"spatial index {index[0]} vs GDAL's {index[1]}"
        column = [ds.GetLayer(0).GetGeometryColumn() for ds in (a, b)]  # FlatGeobuf: '' in both
        if mismatch is None and column[0] != column[1]:
            mismatch = f"geometry column {column[0]!r} vs GDAL's {column[1]!r}"
        return {"tol": 0, "n": a.GetLayer(0).GetFeatureCount(), "differing": 0, "beyond_tol": 0, "max_diff": 0.0, "mismatch": mismatch}


class GeoPackageWrite(FlatGeobufWrite):
    """GeoPackage writes of the GeoParquet fixtures, one per geometry type, as `FlatGeobufWrite`'s.

    terrio's GeoPackage writer takes no options: it writes an R-tree and names the geometry column
    `geom`; GDAL is given the same (`SPATIAL_INDEX=YES`, `GEOMETRY_NAME=geom`). The output is
    compared as `FlatGeobufWrite`'s, the R-tree as the spatial index, and so is the geometry
    column's name. A GeoPackage records its write time (`gpkg_contents.last_change`), so its
    outputs normally differ and every sample is compared. Reference: GDAL 3.13.3.
    """

    DRIVER = GDAL_FORMAT = "GPKG"
    OUT = ".gpkg"
    FIXTURES = {  # name: source fixture
        "polygon_rtree": "poly_wkb_rg64k_zstd_bbox_sorted",
        "point_rtree": "point_wkb_rg64k_zstd_bbox_sorted",
        "line_rtree": "line_wkb_rg64k_zstd_bbox_sorted",
    }
    LCO = ["SPATIAL_INDEX=YES", "GEOMETRY_NAME=geom"]

    @classmethod
    def axes(cls, name: str) -> dict:
        """The values of the matrix's axes for a case.

        Args:
            name: The case's name.

        Returns:
            Its `codec`, `dtype` and `layout`.
        """
        return {**super().axes(name), "layout": "R-tree"}


FORMATS["flatgeobuf-write"], FORMATS["geopackage-write"] = FlatGeobufWrite, GeoPackageWrite
PATHS["flatgeobuf-write"] = [
    "crates/terrio/src/drivers/vector/flatgeobuf.rs",
    "crates/terrio/src/drivers/vector/profile.rs",
    "crates/terrio/src/drivers/vector/mod.rs",  # the writers' dispatch
    "crates/terrio/src/dataset.rs",  # `write_vector`
    "python/src/ops.rs",
    "python/src/vector.rs",
]
PATHS["geopackage-write"] = [
    "crates/terrio/src/drivers/vector/geopackage*",
    "crates/terrio/src/drivers/vector/sqlite*",
    "crates/terrio/src/drivers/vector/profile.rs",
    "crates/terrio/src/drivers/vector/datetime.rs",  # `last_change`
    "crates/terrio/src/drivers/vector/mod.rs",  # helpers the writer calls (`output_wkt`, `trusted_epsg`)
    "crates/terrio/src/dataset.rs",  # the GeoPackage writer's dispatch
    "python/src/ops.rs",
    "python/src/vector.rs",
]


# =============================================================================================
# Rasterize and zonal statistics: features burned into a raster, and a raster summarized per polygon.


class Rasterize(_Operation):
    """Polygons and lines of the FlatGeobuf fixtures burned into a raster, as `gdal_rasterize`.

    The output covers the fixtures' 100 km extent with 25 m pixels (4000 x 4000): a Byte raster
    of 1s for a burned value, or a Float32 raster of the `value` field for an attribute. Pixels no
    feature covers stay 0, without nodata, in both tools. Where features overlap, the last one
    burned wins. Its pixels are compared as the other operations' (`compare_raster`).

    Reference: GDAL 3.13.3.
    """

    DIR, EXT = "flatgeobuf", ".fgb"
    FIXTURES = {name: FlatGeobuf.FIXTURES[name] for name in ("poly_index", "line_index")}
    make = staticmethod(FlatGeobuf.make)
    axes = staticmethod(FlatGeobuf.axes)
    RES = 25.0
    # access: (the value burned, or the attribute field burned, all touched, tolerance)
    CASES = {
        "burn": (1, False, 0.0),
        "burn_all_touched": (1, True, 0.0),
        "attribute": ("value", False, 0.0),
        "attribute_all_touched": ("value", True, 0.0),
        "burn_t1": (1, False, 0.0),
    }
    ACCESS = list(CASES)

    @staticmethod
    def meta(path: Path, access: str) -> dict:
        """What a rasterization reads: the whole fixture.

        Args:
            path: The fixture.
            access: The operation.

        Returns:
            `need_bytes` and the fixture's `path`.
        """
        return {"need_bytes": path.stat().st_size, "path": str(path)}

    @staticmethod
    def op(tool: str, access: str):
        """An operation's call.

        Args:
            tool: `terrio` or `gdal`.
            access: The operation.

        Returns:
            `op(path, warm=False)`, which returns the raster in memory; `warm` burns the warm-up
            file's points on 64 x 64 pixels over their own extent.
        """
        what, all_touched, _ = Rasterize.CASES[access]
        attribute = isinstance(what, str)
        ot = "Float32" if attribute else "Byte"
        if tool == "terrio":
            import terrio

            def op(p, warm=False):
                grid = {"ts": (64, 64)} if warm else {"tr": (Rasterize.RES, Rasterize.RES), "te": GeoParquet.EXTENT}
                burn = {"attribute": what} if attribute else {"burn": what}
                return terrio.rasterize(p, ot=ot, all_touched=all_touched, **burn, **grid)
        else:
            from osgeo import gdal

            gdal.UseExceptions()

            def op(p, warm=False):
                grid = ({"width": 64, "height": 64} if warm else
                        {"xRes": Rasterize.RES, "yRes": Rasterize.RES, "outputBounds": GeoParquet.EXTENT})
                burn = {"attribute": what} if attribute else {"burnValues": [what]}
                return gdal.Rasterize("", p, format="MEM", outputType=gdal.GetDataTypeByName(ot), allTouched=all_touched,
                                      **burn, **grid)
        return op


def compare_zonal(out, ref, tol: float) -> dict:
    """terrio's zonal statistics against GDAL's, zone by zone, as `compare_raster` compares pixels.

    Zones are matched by their `id`. A statistic agrees when it is equal, or missing in both: null
    or NaN (GDAL gives an empty zone's mean as NaN and its min and max as null). Otherwise it
    differs by `|terrio - GDAL| / max(1, |GDAL|)`, infinite where one is missing. Different zones
    put every value beyond the tolerance.

    Args:
        out: terrio's output, a `terrio.Layer` of `id` and the `raster1_b1_` statistics.
        ref: GDAL's output, a vector `MEM` dataset of `id` and the statistics.
        tol: The largest relative difference a value may have.

    Returns:
        `n` values (zones times statistics), `differing`, `beyond_tol`, `max_diff` (finite
        differences), `tol`, `mismatch` (what else differs, or an empty string) and `worst`: the
        zone, statistic and both values of the largest difference.
    """
    cols = out.columns()
    ours = {i: [cols[f"raster1_b1_{s}"][k] for s in Zonal.STATS] for k, i in enumerate(cols["id"])}
    rows = [(f["id"], [f[s] for s in Zonal.STATS]) for f in ref.GetLayer(0)]
    theirs = dict(rows)
    res = {"n": len(rows) * len(Zonal.STATS), "tol": tol, "mismatch": "", "worst": ""}
    if ours.keys() != theirs.keys() or len(cols["id"]) != len(ours) or len(rows) != len(theirs):
        return {**res, "mismatch": f"zones {len(cols['id'])} vs {len(rows)}, {len(ours.keys() ^ theirs.keys())} ids in one only",
                "differing": res["n"], "beyond_tol": res["n"], "max_diff": math.inf}
    missing = lambda v: v is None or math.isnan(v)  # noqa: E731
    differing = beyond = 0
    max_diff, worst = 0.0, -1.0
    for i, values in theirs.items():
        for stat, a, b in zip(Zonal.STATS, ours[i], values, strict=True):
            if a == b or (missing(a) and missing(b)):
                continue
            d = math.inf if missing(a) or missing(b) else abs(a - b) / max(1.0, abs(b))
            differing, beyond = differing + 1, beyond + (d > tol)
            max_diff = max(max_diff, d) if math.isfinite(d) else max_diff
            if d > worst:
                worst, res["worst"] = d, f"zone {i} {stat}: {a} vs GDAL's {b}"
    return {**res, "differing": differing, "beyond_tol": beyond, "max_diff": max_diff}


class Zonal(_Operation):
    """Statistics of the DEM per polygon zone, as `gdal raster zonal-stats`.

    The zones, written beside the GeoTIFF fixtures: `polygons`, 20,000 irregular polygons with
    vertices 12 to 200 m from their centre (holding from no pixel centre to 909), clustered around
    50 points, some overlapping or reaching past the raster's edge, with vertices rounded to the
    centimetre as the vector fixtures' (a few fall on pixel edges); `blocks`, 16 squares of
    1024 x 1024 pixels that tile the raster. A zone counts the pixels whose centre it holds, or
    with all touched every pixel it touches. GDAL's route is its zonal statistics command with its
    default strategy (zone by zone); terrio's is `terrio.zonal_stats`. The warm-up runs on its own small raster and zone,
    both in the DEM's CRS: terrio refuses a zone with a CRS over the warm-up file without one.

    Reference: GDAL 3.13.3.
    """

    STATS = ["count", "sum", "mean", "min", "max"]
    # access: (zones, all touched, relative tolerance): sums in another order differ by ~1e-15
    CASES = {
        "polygons": ("polygons", False, 1e-9),
        "polygons_all_touched": ("polygons", True, 1e-9),
        "polygons_t1": ("polygons", False, 1e-9),
        "blocks": ("blocks", False, 1e-9),
    }
    ACCESS = list(CASES)

    @staticmethod
    def make(out: Path) -> None:
        """Writes the GeoTIFF fixtures, then the zones and the warm-up raster and zone.

        Args:
            out: The directory of the GeoTIFF fixtures.
        """
        import numpy as np
        from osgeo import gdal, ogr, osr

        gdal.UseExceptions()
        GeoTiff.make(out)
        x0, y1 = 500000, 5000000  # the DEM's extent: 4096 pixels of 10 m
        x1, y0 = x0 + 40960, y1 - 40960
        rng = np.random.default_rng(3)
        n = 20_000
        towns = rng.uniform((x0, y0), (x1, y1), (50, 2))
        centres = np.clip(towns[rng.integers(0, 50, n)] + rng.normal(0, 2500, (n, 2)), (x0, y0), (x1, y1))
        polygons = []
        for (cx, cy), k, radius in zip(centres, rng.integers(5, 24, n), rng.uniform(20, 200, n), strict=True):
            a, r = np.sort(rng.uniform(0, 2 * np.pi, k)), radius * rng.uniform(0.6, 1.0, k)
            polygons.append(list(zip(cx + r * np.cos(a), cy + r * np.sin(a), strict=True)))
        step = 10240
        blocks = [[(x, y), (x + step, y), (x + step, y + step), (x, y + step)]
                  for x in range(x0, x1, step) for y in range(y0, y1, step)]
        srs = osr.SpatialReference()
        srs.ImportFromEPSG(32631)

        def write_zones(tmp, rings):
            ds = ogr.GetDriverByName("FlatGeobuf").CreateDataSource(str(tmp))
            lyr = ds.CreateLayer("zones", srs, ogr.wkbPolygon, ["SPATIAL_INDEX=YES"])
            lyr.CreateField(ogr.FieldDefn("id", ogr.OFTInteger64))
            for i, ring in enumerate(rings):
                f = ogr.Feature(lyr.GetLayerDefn())
                f["id"] = i
                pts = ", ".join(f"{x:.2f} {y:.2f}" for x, y in [*ring, ring[0]])
                f.SetGeometry(ogr.CreateGeometryFromWkt(f"POLYGON (({pts}))"))
                lyr.CreateFeature(f)
            lyr = ds = None  # noqa: F841 - closes the file

        warmup = [[(x0, y0), (x0 + 300, y0), (x0 + 300, y0 + 300), (x0, y0 + 300)]]  # in the warm-up raster
        for name, rings in (("polygons", polygons), ("blocks", blocks), ("warmup", warmup)):
            publish(out / f"_zones_{name}.fgb", lambda tmp, rings=rings: write_zones(tmp, rings))
        warm = gdal.GetDriverByName("MEM").Create("", 64, 64, 1, gdal.GDT_Float32)
        warm.SetGeoTransform((x0, 10, 0, y0 + 640, 0, -10))
        warm.SetProjection("EPSG:32631")
        publish(out / "_zonal_warmup.tif", lambda tmp: gdal.Translate(str(tmp), warm, format="GTiff"))

    @classmethod
    def reader(cls, tool: str, access: str, meta: dict):
        """How a tool runs an operation on a fixture, as `_Operation.reader`, with zones compared.

        Args:
            tool: `terrio` or `gdal`.
            access: The operation.
            meta: What `meta` returned for the fixture.

        Returns:
            `(open, items, check, warm)`; `check` returns `(values beyond the tolerance, values,
            compare_zonal's result)` for terrio.
        """
        if access.endswith("_t1"):  # before terrio's and GDAL's thread pools start
            os.environ["RAYON_NUM_THREADS"] = os.environ["GDAL_NUM_THREADS"] = "1"
        run = cls.op(tool, access)  # a terrio worker loads GDAL only for the check, after the timing

        def check(out):
            if tool == "gdal":
                return 0.0, out.GetLayer(0).GetFeatureCount() * len(cls.STATS)
            c = compare_zonal(out, cls.op("gdal", access)(meta["path"]), cls.CASES[access][-1])
            return float(c["beyond_tol"]), c["n"], c

        return (lambda p: p), [run], check, ((lambda p: p), lambda p: run(p, warm=True))

    @staticmethod
    def op(tool: str, access: str):
        """An operation's call.

        Args:
            tool: `terrio` or `gdal`.
            access: The operation.

        Returns:
            `op(path, warm=False)`, which returns one feature per zone in memory: a `terrio.Layer`,
            or a GDAL vector `MEM` dataset. `warm` runs on the warm-up raster and zone instead.
        """
        zones, all_touched, _ = Zonal.CASES[access]

        def inputs(p, warm):
            p = Path(p)
            return str(p.with_name("_zonal_warmup.tif") if warm else p), str(p.with_name(f"_zones_{'warmup' if warm else zones}.fgb"))

        if tool == "terrio":
            import terrio

            def op(p, warm=False):
                raster, z = inputs(p, warm)
                return terrio.zonal_stats(z, raster, stats=Zonal.STATS, all_touched=all_touched)
        else:
            from osgeo import gdal

            gdal.UseExceptions()

            def op(p, warm=False):
                raster, z = inputs(p, warm)
                return gdal.Run("raster", "zonal-stats", input=raster, zones=z, stat=Zonal.STATS, include_field=["id"],
                                pixels="all-touched" if all_touched else "default", output_format="MEM", output="").Output()
        return op


FORMATS["rasterize"], FORMATS["zonal"] = Rasterize, Zonal
PATHS["rasterize"] = [
    "crates/terrio/src/ops/rasterize.rs",
    "crates/terrio/src/ops/mod.rs",
    "python/src/ops.rs",
]
PATHS["zonal"] = [
    "crates/terrio/src/ops/zonal*",
    "crates/terrio/src/ops/mod.rs",
    "crates/terrio/src/ops/rasterize.rs",  # the zones' grid
    "crates/terrio/src/ops/strips.rs",
    "python/src/analysis.rs",
]


ON_REQUEST = {"geotiff-large", "zarr-large", "geoparquet-large"}  # never chosen by changed files: GB fixtures and --memory-max, local


def touched(paths: list[str]) -> list[str]:
    """The formats whose reads go through any of `paths`.

    Args:
        paths: Changed files, relative to the repository root.

    Returns:
        The names of the formats, in the order of `FORMATS`.
    """
    import fnmatch

    hit = lambda patterns: any(fnmatch.fnmatch(p, pat) for p in paths for pat in patterns)  # noqa: E731
    return [f for f in FORMATS if f not in ON_REQUEST and hit(PATHS[f] + _SHARED)]


FORMATS["warp"], FORMATS["terrain"] = Warp, Terrain
PATHS["warp"] = [
    "crates/terrio/src/ops/warp*",
    "crates/terrio/src/ops/mod.rs",
    "crates/terrio/src/crs.rs",
    "crates/terrio-crs/src/*",
    "python/src/ops.rs",
]
PATHS["terrain"] = [
    "crates/terrio/src/ops/dem.rs",
    "crates/terrio/src/ops/window.rs",
    "crates/terrio/src/ops/mod.rs",
    "crates/terrio/src/ops/proximity.rs",
    "crates/terrio/src/ops/calc/*",
    "python/src/terrain.rs",
]


def _shapes(features) -> tuple:
    """Features by their value and vertex sequences, and each value's total area or length.

    Where a ring or a closed line starts, which way a ring or line runs and the order of a
    polygon's holes are the tracer's choice: a closed part's sequence is taken from its smallest
    vertex, any part's in the direction that orders first, and the holes are sorted.

    Args:
        features: `(value, OGR geometry)` pairs: polygons or lines, not multi-geometries.

    Returns:
        A `Counter` of `(value, 128-bit hash of the geometry type and the bytes of the shell's or
        line's vertex sequence and the holes', in sorted order, each marked closed or open)`, and `{value: total area of its polygons or
        length of its lines}`. The hash spares holding both outputs' vertices again as Python
        tuples (about 2 GB for polygonize's).
    """
    import hashlib
    from array import array
    from collections import Counter, defaultdict

    shapes, totals = Counter(), defaultdict(float)
    for value, g in features:
        parts = []
        for part in [g.GetGeometryRef(i) for i in range(g.GetGeometryCount())] or [g]:  # rings, or a line
            p = part.GetPoints()  # None for a multi-geometry's part: an error
            if len(p) > 1 and p[0] == p[-1]:  # closed: any vertex starts it, either way round
                p, r, n = p[:-1], p[-2::-1], len(p) - 1
                first = min(p)  # maybe repeated: every one is a candidate start
                parts.append((True, min(min(p[i:] + p[:i], r[n - 1 - i:] + r[:n - 1 - i]) for i, q in enumerate(p) if q == first)))
            else:
                parts.append((False, min(p, p[::-1])))
        # The geometry type and whether each part is closed: a closed line is not a polygon, nor an open line.
        h = hashlib.blake2b(g.GetGeometryName().encode(), digest_size=16)
        for closed, seq in [parts[0], *sorted(parts[1:])]:  # the shell or line, then the holes
            h.update(struct.pack("<?Q", closed, len(seq)) + array("d", itertools.chain.from_iterable(seq)).tobytes())
        shapes[value, h.digest()] += 1
        totals[value] += g.GetArea() if g.GetGeometryCount() else g.Length()
    return shapes, totals


def compare_features(out, ref, tol: float) -> dict:
    """terrio's features against GDAL's, as `compare_raster`'s comparison for a raster.

    A feature matches one of GDAL's with the same value (the last field of GDAL's layer:
    polygonize's `DN`, contour's `ELEV`) and the same vertex sequence in each ring or line, bit
    for bit, whatever their start, direction or the order of the holes (`_shapes`); a feature
    with no match differs. Each value's total area or length must then agree within the relative tolerance, as
    `scripts/compare_vector_ops_with_gdal.py` checks polygonize (a feature's own area or length,
    from other vertex orders, can differ by more on a tiny ring far from the origin). A different
    feature count, CRS, value field or total puts every feature beyond the tolerance.

    Args:
        out: terrio's output, a `terrio.Layer`.
        ref: GDAL's output, a vector `MEM` dataset of one layer.
        tol: The largest relative difference of a value's total area or length.

    Returns:
        `n` features (GDAL's), `differing` and `beyond_tol` features, `max_diff` (the largest
        relative difference of a total), `tol` and `mismatch` (what else differs, or an empty
        string).
    """
    from osgeo import ogr, osr

    layer = ref.GetLayer(0)
    defn = layer.GetLayerDefn()
    field = defn.GetFieldDefn(defn.GetFieldCount() - 1).GetName()
    n, n_out = layer.GetFeatureCount(), len(out)
    srs = osr.SpatialReference()
    if out.crs_wkt:
        srs.ImportFromWkt(out.crs_wkt)
    mismatch = [
        what for what, bad in (
            (f"features {n_out} vs {n}", n_out != n),
            (f"no {field} field", field not in out.fields),
            ("crs", not srs.IsSame(layer.GetSpatialRef() or osr.SpatialReference(), ["IGNORE_DATA_AXIS_TO_SRS_AXIS_MAPPING=YES"])),
        ) if bad
    ]
    if field not in out.fields:
        return {"n": n, "tol": tol, "mismatch": "; ".join(mismatch), "differing": n, "beyond_tol": n, "max_diff": math.inf}
    ours, our_totals = _shapes((v, ogr.CreateGeometryFromWkb(w)) for v, w in zip(out.columns()[field], out.to_wkb()))
    theirs, their_totals = _shapes((f.GetField(field), f.GetGeometryRef()) for f in layer)
    diff, value = max(((abs(a - b) / (max(abs(a), abs(b)) or 1), v) for v in our_totals.keys() | their_totals.keys()
                       for a, b in [(our_totals.get(v, 0.0), their_totals.get(v, 0.0))]), key=lambda x: x[0], default=(0.0, None))
    if diff > tol:
        mismatch.append(f"{field} {value}: total {'area' if layer.GetGeomType() == ogr.wkbPolygon else 'length'} differs by {diff:.3g}")
    unmatched = max(n, n_out) - sum((ours & theirs).values())
    return {"n": n, "tol": tol, "mismatch": "; ".join(mismatch), "differing": unmatched, "max_diff": diff,
            "beyond_tol": n if mismatch else unmatched}


class Vectorize(_Operation):
    """Rasters to features: polygons of equal pixels, as `gdal_polygonize`, and contour lines, as `gdal_contour`.

    Reference: GDAL 3.13.3.
    """

    # The class map: the DEM's elevations in 15 classes 200 m apart, whose noisy edges make
    # 645,832 polygons (317,596 8-connected).
    FIXTURES = {**_Operation.FIXTURES, "u8_classes": ("uint8", 1, 4096, "DEFLATE", 1, "cog", "BAND", 512)}
    # access: (input fixture, operation, its argument, relative tolerance of a value's total area or length)
    # The conformance scripts' relative tolerances: polygon areas 1e-9, contour lengths 1e-10.
    CASES = {
        "polygonize": ("u8_classes", "polygonize", 4, 1e-9),  # 4-connected, as gdal_polygonize's default
        "polygonize8": ("u8_classes", "polygonize", 8, 1e-9),
        "contour": ("f32_none", "contour", 200.0, 1e-10),  # every 200 m: 440,113 lines
    }
    ACCESS = list(CASES)
    meta = classmethod(Terrain.meta.__func__)
    compare = staticmethod(compare_features)

    @staticmethod
    def axes(name: str) -> dict:
        """The values of the matrix's axes for a fixture.

        Args:
            name: The fixture's name.

        Returns:
            As `GeoTiff.axes`.
        """
        return {"codec": "DEFLATE", "dtype": "uint8", "layout": "cog/band/1b"} if name == "u8_classes" else GeoTiff.axes(name)

    @staticmethod
    def make(out: Path) -> None:
        """Writes the GeoTIFF fixtures, then the class map from the DEM's elevations.

        Args:
            out: The directory of the GeoTIFF fixtures.
        """
        import numpy as np
        from osgeo import gdal

        GeoTiff.make(out)
        path = out / "u8_classes.tif"
        if path.exists():
            return
        mem = gdal.GetDriverByName("MEM").Create("", 4096, 4096, 1, gdal.GDT_Byte)
        mem.SetGeoTransform((500000, 10, 0, 5000000, 0, -10))
        mem.SetProjection("EPSG:32631")
        mem.GetRasterBand(1).WriteArray(((terrain(np, 4096, 1, "float32")[0] + 1000) // 200).astype("uint8"))
        publish(path, lambda tmp: gdal.Translate(str(tmp), mem, format="COG", creationOptions=["COMPRESS=DEFLATE", "BLOCKSIZE=512"]))
        print(f"{path.name}: {path.stat().st_size >> 20} MB", flush=True)

    @staticmethod
    def size(out) -> int:
        """The values of GDAL's output: its features.

        Args:
            out: GDAL's output.

        Returns:
            The count.
        """
        return out.GetLayer(0).GetFeatureCount()

    @staticmethod
    def op(tool: str, access: str):
        """An operation's call.

        Args:
            tool: `terrio` or `gdal`.
            access: The operation.

        Returns:
            `op(path, warm=False)`, which returns the features in memory: a `terrio.Layer`, or a
            GDAL vector `MEM` dataset.
        """
        _, what, arg, _ = Vectorize.CASES[access]
        if tool == "terrio":
            import terrio

            if what == "polygonize":
                return lambda p, warm=False: terrio.polygonize(p, connectedness=arg)
            return lambda p, warm=False: terrio.contour(p, interval=arg)
        from osgeo import gdal, ogr

        gdal.UseExceptions()
        ogr.UseExceptions()

        def op(p, warm=False):
            src = gdal.Open(p)
            band = src.GetRasterBand(1)
            out = ogr.GetDriverByName("MEM").CreateDataSource("")
            if what == "polygonize":  # as gdal_polygonize: the band's mask, the value in `DN`
                layer = out.CreateLayer("polygons", src.GetSpatialRef(), ogr.wkbPolygon)
                layer.CreateField(ogr.FieldDefn("DN", ogr.OFTInteger))
                gdal.Polygonize(band, band.GetMaskBand(), layer, 0, ["8CONNECTED=8"] if arg == 8 else [])
            else:  # as gdal_contour -a ELEV -i: `ID` and `ELEV` fields
                layer = out.CreateLayer("contour", src.GetSpatialRef(), ogr.wkbLineString)
                layer.CreateField(ogr.FieldDefn("ID", ogr.OFTInteger))
                layer.CreateField(ogr.FieldDefn("ELEV", ogr.OFTReal))
                gdal.ContourGenerateEx(band, layer, options=[f"LEVEL_INTERVAL={arg}", "ID_FIELD=0", "ELEV_FIELD=1"])
            return out

        return op


FORMATS["vectorize"] = Vectorize
PATHS["vectorize"] = [
    "crates/terrio/src/ops/polygonize.rs",
    "crates/terrio/src/ops/contour.rs",
    "crates/terrio/src/ops/sample.rs",  # contour's input checks
    "crates/terrio/src/ops/mod.rs",
    "python/src/ops.rs",  # `terrio.polygonize`
    "python/src/analysis.rs",  # `terrio.contour`
    "python/src/vector.rs",  # the `terrio.Layer` both return
]


def compare_by_id(out, ref, tol: float) -> dict:
    """terrio's features against GDAL's, grouped by `id`, as `compare_raster`'s comparison for a raster.

    A clip can split a source feature into several parts, as one multi-geometry or as several
    features with the source's `id` (both tools split a single-type layer's features so), so each
    `id`'s geometries are compared as their single parts, each normalized by GEOS
    (`OGRGeometry.Normalize`: ring starts and orientation, line direction). An `id` is identical when its parts
    have the same WKB as GDAL's, in any order. Otherwise it differs by a measure of position:
    polygons by the area of their symmetric difference over the larger area, as
    `scripts/compare_topology_with_gdal.py` compares buffers; lines and points part by part (the
    parts sorted), by the largest difference of their vertices in order over the largest
    coordinate (in x and y), or infinitely when their part or vertex counts or topological
    dimensions differ. With a tolerance of 0, any difference is beyond it. Attributes other than `id` are not compared. An
    `id` only one of them has, no `id` field, or another CRS puts every `id` beyond the tolerance.

    Args:
        out: terrio's output, a `terrio.Layer` with an `id` field.
        ref: GDAL's output, a vector `MEM` dataset of one layer with an `id` field.
        tol: The largest relative difference of an `id`'s geometry.

    Returns:
        As `compare_features`, in features: `n` (GDAL's, as `Vectorize.size` counts them), and
        `differing` and `beyond_tol`, GDAL's features of the `id`s that differ; `max_diff`, `tol`
        and `mismatch`.
    """
    from collections import Counter

    from osgeo import ogr, osr

    ogr.UseExceptions()  # GEOS refusing a polygon raises, as `diff` expects

    def parts(rows):
        """`{id: [single parts]}`, each part normalized."""
        out = {}
        for i, g in rows:
            out.setdefault(int(i), [])  # a null geometry: no parts
            if g is None:
                continue
            g = g.Normalize()
            multi = ogr.GT_IsSubClassOf(g.GetGeometryType(), ogr.wkbGeometryCollection)
            out[int(i)] += [g.GetGeometryRef(k).Clone() for k in range(g.GetGeometryCount())] if multi else [g]
        return out

    def vertices(g):
        """Every vertex of a part, its rings' included."""
        if g.GetGeometryCount():
            return [p for k in range(g.GetGeometryCount()) for p in vertices(g.GetGeometryRef(k))]
        return [tuple(p[:2]) for p in g.GetPoints() or []]

    def diff(a, b):
        """The relative difference of an `id`'s parts from GDAL's: see above."""
        dims = {g.GetDimension() for g in a}
        if dims != {g.GetDimension() for g in b} or len(dims) != 1:
            return math.inf
        if dims == {2}:
            ua, ub = ogr.Geometry(ogr.wkbMultiPolygon), ogr.Geometry(ogr.wkbMultiPolygon)
            for u, gs in ((ua, a), (ub, b)):
                for g in gs:
                    u.AddGeometry(g)
            try:
                return ua.SymDifference(ub).GetArea() / (max(ua.GetArea(), ub.GetArea()) or 1)
            except RuntimeError:  # GEOS refuses an invalid polygon (the synthetic ones self-intersect)
                return math.inf
        pa, pb = sorted(vertices(g) for g in a), sorted(vertices(g) for g in b)
        if [len(v) for v in pa] != [len(v) for v in pb]:
            return math.inf
        scale = max((abs(c) for v in pb for p in v for c in p), default=0.0) or 1
        return max((abs(x - y) for u, v in zip(pa, pb) for p, q in zip(u, v) for x, y in zip(p, q)), default=0.0) / scale

    layer = ref.GetLayer(0)
    n = layer.GetFeatureCount()
    if "id" not in out.fields:
        return {"n": n, "tol": tol, "mismatch": "no id field", "differing": n, "beyond_tol": n, "max_diff": math.inf}
    features = Counter()  # GDAL's features of each id: a clip splits an id into several

    def rows():
        for f in layer:
            features[int(f.GetField("id"))] += 1
            g = f.GetGeometryRef()
            yield f.GetField("id"), g.Clone() if g is not None else None  # owned, past `f`

    theirs = parts(rows())
    ours = parts((i, ogr.CreateGeometryFromWkb(w) if w else None) for i, w in zip(out.columns()["id"], out.to_wkb()))
    srs = osr.SpatialReference()
    if out.crs_wkt:
        srs.ImportFromWkt(out.crs_wkt)
    mismatch = [
        what for what, bad in (
            (f"{len(ours.keys() ^ theirs.keys())} ids in one only", ours.keys() != theirs.keys()),
            ("crs", not srs.IsSame(layer.GetSpatialRef() or osr.SpatialReference(), ["IGNORE_DATA_AXIS_TO_SRS_AXIS_MAPPING=YES"])),
        ) if bad
    ]
    differing, beyond, max_diff = 0, 0, 0.0
    for i in ours.keys() & theirs.keys():
        a, b = ours[i], theirs[i]
        if sorted(bytes(g.ExportToIsoWkb()) for g in a) == sorted(bytes(g.ExportToIsoWkb()) for g in b):
            continue
        d = diff(a, b)
        differing, max_diff = differing + features[i], max(max_diff, d)
        if d > tol or tol == 0:
            beyond += features[i]
    return {"n": n, "tol": tol, "mismatch": "; ".join(mismatch), "differing": differing, "max_diff": max_diff,
            "beyond_tol": n if mismatch else beyond}


class VectorOps(_Operation):
    """Vector operations on the FlatGeobuf fixtures, as `ogr2ogr`, `gdal vector clip` and `gdal vector buffer`.

    Each reads its fixture and returns the features in memory: terrio's `Layer.to_crs`,
    `simplify`, `clip_vector` and `buffer`; GDAL's `VectorTranslate` (`dstSRS`,
    `simplifyTolerance`), and `gdal vector clip` and `gdal vector buffer`, each to a `MEM`
    dataset. terrio's clip follows `gdal vector clip`, which splits a line leaving and entering
    the box into one feature per part in a single-type layer, where `ogr2ogr -clipsrc` makes a
    multi-geometry. Outputs are compared by `id` (`compare_by_id`). Some of the synthetic polygons
    self-intersect, which terrio's clip and buffer refuse, so those two run on the lines and on
    `poly_valid_noindex`: the valid polygons of `poly_noindex` (GEOS's `ST_IsValid`). A line
    that crosses itself is split at the crossing by GDAL (GEOS's intersection nodes it), and by
    terrio's clip likewise. Reference: GDAL 3.13.3.
    """

    DIR, EXT = "flatgeobuf", ".fgb"
    FIXTURES = {k: FlatGeobuf.FIXTURES[k] for k in ("poly_noindex", "line_noindex")}
    # The valid polygons of `poly_noindex`, a subset of its features.
    FIXTURES["poly_valid_noindex"] = ("polygon", f"valid of {FlatGeobuf.FIXTURES['poly_noindex'][1]}", False)
    size = staticmethod(Vectorize.size)
    compare = staticmethod(compare_by_id)
    # access: (input fixture, operation, its argument, relative tolerance of an id's geometry: see
    # compare_by_id). Reprojection and simplification match GDAL's bit for bit; a buffer's arcs
    # differ within the 5e-4 of scripts/compare_topology_with_gdal.py.
    CASES = {
        "reproject": ("poly_noindex", "reproject", "EPSG:4326", 0.0),
        "simplify": ("poly_noindex", "simplify", 10.0, 0.0),  # metres, topology-preserving: ogr2ogr -simplify
        # The middle half of the extent on each axis.
        "clip": ("line_noindex", "clip", 0.5, 1e-9),
        "buffer": ("line_noindex", "buffer", 5.0, 5e-4),  # metres, 8 segments a quadrant
        "clip_polygons": ("poly_valid_noindex", "clip", 0.5, 1e-9),
        "buffer_polygons": ("poly_valid_noindex", "buffer", 5.0, 5e-4),
    }
    ACCESS = list(CASES)

    @staticmethod
    def make(out: Path) -> None:
        """Writes the FlatGeobuf fixtures, and the valid polygons of `poly_noindex`.

        Args:
            out: The directory of the format's fixtures.
        """
        FlatGeobuf.make(out)
        publish(out / "poly_valid_noindex.fgb", lambda tmp: VectorOps.write_valid_polygons(out / "poly_noindex.fgb", tmp))

    @staticmethod
    def write_valid_polygons(src: Path, dst: Path) -> None:
        """Writes the valid features of a FlatGeobuf file (GEOS's `ST_IsValid`), without a spatial index.

        GEOS's warning for each invalid one is silenced.

        Args:
            src: The file, its layer named `data`.
            dst: The FlatGeobuf file to write.
        """
        from osgeo import gdal

        gdal.UseExceptions()
        with gdal.quiet_errors():
            gdal.VectorTranslate(str(dst), str(src), format="FlatGeobuf", layerName="data", SQLDialect="SQLITE",
                                 SQLStatement="SELECT * FROM data WHERE ST_IsValid(geometry)", layerCreationOptions=["SPATIAL_INDEX=NO"])

    @classmethod
    def axes(cls, name: str) -> dict:
        """The values of the matrix's axes for a fixture.

        Args:
            name: The fixture's name.

        Returns:
            Its `codec`, `dtype` and `layout`, as `FlatGeobuf.axes`'s.
        """
        geom, rows, index = cls.FIXTURES[name]
        return {"codec": "flatgeobuf", "dtype": geom, "layout": f"{'index' if index else 'no index'}/{rows}"}

    @classmethod
    def meta(cls, path: Path, access: str) -> dict | None:
        """What an operation reads, for its own input fixture only: the whole file.

        Args:
            path: The fixture.
            access: The operation.

        Returns:
            `need_bytes` and the fixture's `path`, or `None` for another operation's input.
        """
        return {"need_bytes": path.stat().st_size, "path": str(path)} if path.stem == cls.CASES[access][0] else None

    @staticmethod
    def op(tool: str, access: str):
        """An operation's call.

        Args:
            tool: `terrio` or `gdal`.
            access: The operation.

        Returns:
            `op(path, warm=False)`, which returns the features in memory: a `terrio.Layer`, or a
            GDAL vector `MEM` dataset.
        """
        _, what, arg, _ = VectorOps.CASES[access]
        box = None
        if what == "clip":  # `arg` of the extent on each axis, centred
            x0, y0, x1, y1 = GeoParquet.EXTENT
            dx, dy = (x1 - x0) * arg / 2, (y1 - y0) * arg / 2
            box = ((x0 + x1) / 2 - dx, (y0 + y1) / 2 - dy, (x0 + x1) / 2 + dx, (y0 + y1) / 2 + dy)
        if tool == "terrio":
            import terrio

            return {
                "reproject": lambda p, warm=False: terrio.open_vector(p).layers[0].to_crs(arg),
                "simplify": lambda p, warm=False: terrio.simplify(p, arg),
                "clip": lambda p, warm=False: terrio.clip_vector(p, bbox=box),
                "buffer": lambda p, warm=False: terrio.buffer(p, arg, quadrant_segments=8),
            }[what]
        from osgeo import gdal

        gdal.UseExceptions()
        if what in ("clip", "buffer"):
            kw = {"bbox": list(box)} if box else {"distance": arg, "quadrant_segments": 8}
            return lambda p, warm=False: gdal.Run("vector", what, input=p, output="", output_format="MEM", **kw).Output()
        kw = {"reproject": {"dstSRS": arg}, "simplify": {"simplifyTolerance": arg}}[what]
        return lambda p, warm=False: gdal.VectorTranslate("", p, format="MEM", **kw)


FORMATS["vector-ops"] = VectorOps
PATHS["vector-ops"] = [
    "crates/terrio/src/vector/mod.rs",  # `reproject_layer`
    "crates/terrio/src/crs.rs",
    "crates/terrio-crs/src/*",  # the transformations `reproject_layer` runs
    "crates/terrio/src/ops/vector_filter.rs",  # clip's layer reads
    "python/src/ops.rs",  # `terrio.open_vector`
    "crates/terrio/src/ops/simplify.rs",
    "crates/terrio/src/ops/vector_clip.rs",
    "crates/terrio/src/ops/vector_geom.rs",
    "crates/terrio/src/ops/topology.rs",  # `buffer`
    "crates/terrio/src/drivers/vector/flatgeobuf.rs",
    "python/src/vector_geom.rs",  # `terrio.simplify`, `terrio.clip_vector`
    "python/src/analysis.rs",  # `terrio.buffer`
    "python/src/vector.rs",  # `Layer.to_crs`
]


# =============================================================================================
# The command line: terrio's commands against GDAL's programs, process start included


class Cli:
    """terrio's commands against GDAL's programs on a GeoTIFF fixture, each run as a process.

    A sample runs one command to completion, timed from the command's spawn to its exit:
    process start, argument parsing, the read and the output written to local disk. terrio runs
    as `python -P -m terrio`: the command `pip install terrio` installs (the interpreter, then the
    extension module's command line), with `-P` (Python 3.11+) so that the working directory
    cannot shadow the build installed or on `PYTHONPATH` (`--base`); the `native` tool
    (`--terrio-bin`) runs terrio's command-line binary instead. An HTTP source is the URL for
    terrio and `/vsicurl/` and the URL for GDAL; its bytes are the server's. GDAL runs its classic
    programs (`gdalinfo`, `gdal_translate`, `ogr2ogr`, not `gdal raster ...`) from `gdalinfo`'s
    directory: the interpreter's, a conda environment's, else the one on `PATH`; the first case
    checks that `gdalinfo` is the version of the GDAL bindings. `init` is the same tool's `info`
    of the warm-up file: a process start. Bytes are every byte the process read (`rchar` of the
    reaped child), its own start included: Python's modules for terrio, `proj.db` for GDAL. Peak
    memory is the command's own `ru_maxrss`, from `wait4`; a child forked from the worker
    reports at least about 14 MB (`true` started the same way reports 13.5 MB). GDAL's program
    writes the reference output once per case, untimed (killed after `REFERENCE_TIMEOUT`); after
    each terrio sample the outputs are compared: `info`'s size, geotransform (within 1e-12
    relative or 1e-8), band count and each band's type and nodata, not its CRS or metadata; a
    raster's every pixel and overview as `GeoTiffWrite.compare`; a vector's features as
    `GeoPackageWrite.compare`. On Linux a timed command dies with its worker (`PR_SET_PDEATHSIG`),
    so a timed-out sample's command does not run on into the next. Reference: GDAL 3.13.3.
    """

    DIR, EXT = "geotiff", ".tif"
    SOURCES = ["local", "http"]
    FIXTURES = {"u16_deflate_p2": GeoTiff.FIXTURES["u16_deflate_p2"]}  # a 4096 x 4096 uint16 COG
    make = staticmethod(GeoTiff.make)
    axes = staticmethod(GeoTiff.axes)
    COMPARES_OUTPUT = True  # `check` compares the output with GDAL's: the worker hashes no values
    CHILD_PROCESS = True  # an item returns `(output, the command's peak memory in MB)`
    REFERENCE_TIMEOUT = 900  # seconds: the reference runs once per case, untimed, outside `run --timeout`
    WARM = (["info", "{src}"], ["gdalinfo", "{src}"])  # terrio's arguments, GDAL's command
    # access: (input fixture, terrio's arguments, GDAL's command, output extension). A command
    # without `{dst}` writes its output to standard output. Both COGs copy the source's overviews
    # (`OVERVIEWS=AUTO`, both tools' default).
    CASES = {
        "info": ("u16_deflate_p2", ["info", "--json", "{src}"], ["gdalinfo", "-json", "{src}"], ".json"),
        "translate_window": ("u16_deflate_p2", ["translate", "--srcwin", "1000", "1000", "2048", "2048", "{src}", "{dst}"],
                             ["gdal_translate", "-q", "-srcwin", "1000", "1000", "2048", "2048", "{src}", "{dst}"], ".tif"),
        "convert_cog": ("u16_deflate_p2", ["convert", "-f", "COG", "--co", "COMPRESS=DEFLATE", "{src}", "{dst}"],
                        ["gdal_translate", "-q", "-of", "COG", "-co", "COMPRESS=DEFLATE", "-co", "NUM_THREADS={threads}", "{src}", "{dst}"], ".tif"),
    }
    ACCESS = list(CASES)

    @staticmethod
    @functools.cache
    def gdal_bin() -> Path | None:
        """The directory of GDAL's programs: `gdalinfo`'s beside the interpreter (a conda environment's, as the bindings'), else on `PATH`.

        Returns:
            The directory, or `None` without a `gdalinfo`.
        """
        import shutil

        found = shutil.which("gdalinfo", path=str(Path(sys.executable).parent)) or shutil.which("gdalinfo")
        return Path(found).parent if found else None

    @staticmethod
    def program(name: str) -> str:
        """A GDAL program, from `gdalinfo`'s directory: all of one installation, the version `check_gdal` checks.

        Args:
            name: The program's name.

        Returns:
            Its path, or the name when there is no `gdalinfo` (`check_gdal` then fails).
        """
        return str(Cli.gdal_bin() / name) if Cli.gdal_bin() else name

    @staticmethod
    @functools.cache
    def check_gdal() -> None:
        """Checks once that `gdalinfo` is the GDAL of the bindings that write and compare the references.

        Raises:
            RuntimeError: Another version, or no `gdalinfo`.
        """
        from osgeo import gdal

        try:
            out = subprocess.run([Cli.program("gdalinfo"), "--version"], capture_output=True, text=True, check=True).stdout
        except (OSError, subprocess.CalledProcessError) as exc:
            raise RuntimeError(f"gdalinfo --version: {exc}") from exc
        found = (out.split() + ["", ""])[1].rstrip(",")  # `GDAL 3.13.3 "Iowa City", released ...`, `GDAL 3.8.4, released ...`
        if found != gdal.__version__:
            raise RuntimeError(f"{Cli.program('gdalinfo')} is {out.strip()}, the bindings GDAL {gdal.__version__}")

    @staticmethod
    def command(tool: str, args: list[str], src: str, dst: Path | None = None, worker: bool = True,
                timeout: float | None = None) -> float:
        """Runs a command to completion; its standard output goes to `dst` when it names no output.

        In a worker on Linux, the command is killed when the worker dies (`PR_SET_PDEATHSIG`): a
        sample that times out does not leave it running into the next. The runner, whose HTTP
        server thread runs, starts its commands without that hook, which runs between fork and exec.

        Args:
            tool: `terrio` or `gdal`.
            args: terrio's arguments or GDAL's command, with `{src}`, `{dst}` and `{threads}`.
            src: The input.
            dst: The output, or `None` to discard the standard output.
            worker: Whether this is a worker's command, to die with the worker.
            timeout: Seconds before the command is killed, or `None` to wait for it.

        Returns:
            The command's peak resident memory in MB (its `ru_maxrss`).

        Raises:
            RuntimeError: The command could not start, timed out, or failed: its last line of
                standard error.
        """
        src = src if tool == "terrio" else _vsi(src)  # an HTTP source through /vsicurl/ for GDAL
        argv = [a.format(src=src, dst=dst, threads=os.environ.get("GDAL_NUM_THREADS", "1")) for a in args]
        # The native tool's binary (--terrio-bin), else `python -P -m terrio`: -P, so the working
        # directory cannot shadow the terrio installed or on PYTHONPATH (--base)
        native = os.environ.get("PERF_MATRIX_TERRIO_BIN")
        if tool == "terrio" and not native and sys.version_info < (3, 11):
            raise RuntimeError("the cli formats need Python 3.11 or later (python -P)")
        entry = [native] if native else [sys.executable, "-P", "-m", "terrio"]
        argv = [*entry, *argv] if tool == "terrio" else [Cli.program(argv[0]), *argv[1:]]
        hook = None
        if worker and sys.platform.startswith("linux"):
            parent, prctl = os.getpid(), _libc().prctl  # looked up before the fork

            def die_with_worker():
                prctl(1, 9)  # PR_SET_PDEATHSIG, SIGKILL
                if os.getppid() != parent:  # the worker died before the call
                    os._exit(1)

            hook = die_with_worker

        with (open(dst, "wb") if dst and "{dst}" not in args else contextlib.nullcontext(subprocess.DEVNULL)) as out, \
                tempfile.TemporaryFile() as err:
            try:
                p = subprocess.Popen(argv, stdout=out, stderr=err, preexec_fn=hook)
            except OSError as exc:
                raise RuntimeError(f"{argv[0]}: {exc}") from exc
            import signal

            expired, exited, gate = threading.Event(), threading.Event(), threading.Lock()

            def kill():  # os.kill, not Popen.kill, whose poll could reap the command before wait4
                with gate:  # never after the command is reaped: its pid could be another process's
                    if exited.is_set():
                        return
                    expired.set()
                    with contextlib.suppress(ProcessLookupError):
                        os.kill(p.pid, signal.SIGKILL)

            timer = threading.Timer(timeout, kill) if timeout else None
            if timer:
                timer.start()
            try:
                # Wait for the exit without reaping (the pid stays the command's), close the gate,
                # then reap: the command's own rusage, not every child's.
                os.waitid(os.P_PID, p.pid, os.WEXITED | os.WNOWAIT)
                with gate:
                    exited.set()
                _, status, usage = os.wait4(p.pid, 0)
            finally:
                if timer:
                    timer.cancel()
            p.returncode = os.waitstatus_to_exitcode(status)
            if expired.is_set() and p.returncode == -signal.SIGKILL:  # killed by the timer, not finished first
                raise RuntimeError(f"{'terrio' if tool == 'terrio' else args[0]} timeout: over {timeout:.0f} s")
            if p.returncode:
                err.seek(0)
                last = (err.read().decode(errors="replace").strip().splitlines() or [""])[-1][:300]
                raise RuntimeError(f"{'terrio' if tool == 'terrio' else args[0]} exit {p.returncode}: {last}")
        return usage.ru_maxrss / (1024**2 if sys.platform == "darwin" else 1024)  # bytes on macOS, KiB on Linux

    @classmethod
    def meta(cls, path: Path, access: str) -> dict | None:
        """Writes GDAL's reference output of a case, untimed, and what the samples need.

        Args:
            path: The fixture.
            access: The command.

        Returns:
            The output directory and reference; `n`, the values compared (bands for `info`,
            pixels of every band and overview, features); `need_bytes`, the input's size; or
            `None` for another command's input.
        """
        fixture, _, gdal_args, ext = cls.CASES[access]
        if path.stem != fixture:
            return None
        cls.check_gdal()
        out = _writes_dir(path.parent)
        ref = out / f"gdal-reference{ext}"
        cls.command("gdal", gdal_args, str(path), ref, worker=False, timeout=cls.REFERENCE_TIMEOUT)
        return {"out": str(out), "ref": str(ref), "n": cls.values(ref), "need_bytes": path.stat().st_size}

    @staticmethod
    def values(ref: Path) -> int:
        """The values of GDAL's output that a comparison counts.

        Args:
            ref: GDAL's output.

        Returns:
            Its bands (`info`), pixels of every band and overview level, or features.
        """
        from osgeo import gdal

        gdal.UseExceptions()
        if ref.suffix == ".json":
            return len(json.loads(ref.read_text())["bands"])
        ds = gdal.OpenEx(str(ref))
        if ds.RasterCount:
            bands = [ds.GetRasterBand(b) for b in range(1, ds.RasterCount + 1)]
            return sum(o.XSize * o.YSize for b in bands for o in [b, *(b.GetOverview(i) for i in range(b.GetOverviewCount()))])
        return ds.GetLayer(0).GetFeatureCount()

    @staticmethod
    def compare(path: Path, ref: Path) -> dict:
        """Compares terrio's output with GDAL's.

        Args:
            path: terrio's output.
            ref: GDAL's output.

        Returns:
            The comparison, as `GeoTiffWrite.compare`'s.
        """
        if path.suffix == ".tif":
            return GeoTiffWrite.compare(path, ref, 0)
        if path.suffix == ".gpkg":
            return GeoPackageWrite.compare(path, ref)
        a, b = json.loads(path.read_text()), json.loads(ref.read_text())
        gt, ggt = a.get("geo_transform"), b.get("geoTransform")
        # As `GeoTiffWrite.compare`'s geotransforms: within 1e-12 relative or 1e-8
        same_gt = gt == ggt or (gt is not None and ggt is not None and len(gt) == len(ggt)
                                and all(math.isclose(x, y, rel_tol=1e-12, abs_tol=1e-8) for x, y in zip(gt, ggt)))
        fields = [("size", a["size"], b["size"], a["size"] == b["size"]), ("geotransform", gt, ggt, same_gt),
                  ("bands", len(a["bands"]), len(b["bands"]), len(a["bands"]) == len(b["bands"]))]
        for x, y in zip(a["bands"], b["bands"]):
            fields += [(f"band {y['band']} type", x["data_type"], y["type"], x["data_type"] == y["type"]),
                       (f"band {y['band']} nodata", x["nodata"], y.get("noDataValue"), x["nodata"] == y.get("noDataValue"))]
        mismatch = next((f"{what} {x} vs GDAL's {y}" for what, x, y, same in fields if not same), None)
        return {"tol": 0, "n": len(b["bands"]), "differing": 0, "beyond_tol": 0, "max_diff": 0.0, "mismatch": mismatch}

    @classmethod
    def reader(cls, tool: str, access: str, meta: dict):
        """How a tool runs a command on a fixture, in the shape of a read: the process is the timed item.

        Args:
            tool: `terrio` or `gdal`.
            access: The command.
            meta: What `meta` returned for the fixture.

        Returns:
            `(open, items, check, warm)`, as a format's `reader`; the item returns `(output, peak
            memory in MB)`. `check` returns `(values beyond tolerance, n, comparison)` for
            terrio's output and `(0, n)` for GDAL's; it deletes
            the output.
        """
        _, terrio_args, gdal_args, ext = cls.CASES[access]
        args = terrio_args if tool == "terrio" else gdal_args
        out = Path(meta["out"])

        def item(src):
            dst = out / f"{tool}-{os.getpid()}{ext}"
            return dst, cls.command(tool, args, src, dst)

        def check(done):
            dst = done[0]
            try:
                if tool == "gdal":
                    return 0, meta["n"]
                c = cls.compare(dst, Path(meta["ref"]))
                return c["beyond_tol"] + bool(c["mismatch"]), meta["n"], c
            finally:
                if dst.exists():
                    GeoTiffWrite.remove(dst)

        warm = cls.WARM[tool != "terrio"]
        return (lambda p: p), [item], check, ((lambda p: p), lambda p: cls.command(tool, warm, p))


class CliVector(Cli):
    """terrio's `convert` against `ogr2ogr` on a FlatGeobuf fixture, as `Cli`'s commands."""

    DIR, EXT = "flatgeobuf", ".fgb"
    FIXTURES = {"poly_index": FlatGeobuf.FIXTURES["poly_index"]}  # 400,000 polygons
    make = staticmethod(FlatGeobuf.make)
    axes = staticmethod(FlatGeobuf.axes)
    WARM = (["info", "{src}"], ["ogrinfo", "-so", "-al", "{src}"])
    CASES = {"convert_gpkg": ("poly_index", ["convert", "{src}", "{dst}"], ["ogr2ogr", "-f", "GPKG", "{dst}", "{src}"], ".gpkg")}
    ACCESS = list(CASES)


class Mcp(Cli):
    """`Cli`'s commands as tool calls to terrio's MCP server (`terrio mcp`), against GDAL's programs.

    terrio's tool is one `tools/call` on a session the warm-up started: `init` is a cold session
    (the server's start, `initialize` and an `info` call of the warm-up file), the read one call of
    the warm session. `info`'s output is the JSON document of the reply's text, followed by
    nothing but `terrio: warning:` lines (the server appends standard error, and cuts a text over
    100,000 bytes). The
    server runs each call as a `python -m terrio <command>` process of its own, so a call costs a
    command's process and the server's round trip; compare a case with `cli`'s, whose GDAL side is
    the same. `PYTHONSAFEPATH=1` keeps the working directory from shadowing the build, in the
    server and the commands it starts, as `-P` does for `cli`. Peak memory is the largest of the
    server's and of the commands it ran (`wait4` of the server, the warm-up's `info` included),
    read once the session is closed after the timed call. Bytes are not counted (`COUNTS_BYTES`):
    the commands are the server's children, not the worker's. The server is not killed with the
    worker: a dead worker closes its standard input, and the server then kills its running
    command, which a signal killing the server would leave running; its standard error goes to a
    temporary file, so it cannot hold the runner's pipe, and a server that exits reports its last
    line. The server checks whether a command has exited
    about every tenth of the time it has run, 1 to 50 ms apart, so a call takes at least the
    command and up to about a tenth of its time more. Reference: GDAL 3.13.3.
    """

    COUNTS_BYTES = False  # the report lists no bytes for these rows
    SOURCES = ["local"]

    @staticmethod
    def session() -> tuple:
        """Starts `terrio mcp` and initializes it, as a client does.

        Returns:
            `(call, close)`: `call(name, args)` returns a tool call's content text and raises
            `RuntimeError` for an error result; `close()` ends the session and returns the peak
            memory in MB of the server and its commands.

        Raises:
            RuntimeError: On Python before 3.11, which ignores `PYTHONSAFEPATH`.
        """
        if sys.version_info < (3, 11):
            raise RuntimeError("the mcp formats need Python 3.11 or later (PYTHONSAFEPATH)")
        # Its standard error goes to a file, not a pipe, so it cannot hold the runner's pipe, and
        # the reason of a server that exits is still reported.
        err = tempfile.TemporaryFile()
        p = subprocess.Popen([sys.executable, "-m", "terrio", "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                             stderr=err, text=True, encoding="utf-8", env={**os.environ, "PYTHONSAFEPATH": "1"})
        ids, peak = itertools.count(), []

        def exited():
            """Why the server gave no reply.

            Returns:
                `the server exited`, with the last line of its standard error if it wrote one.
            """
            err.seek(0)
            last = (err.read().decode(errors="replace").strip().splitlines() or [""])[-1][:300]
            return "the server exited" + (f": {last}" if last else "")

        def send(message):
            """Writes a JSON-RPC message; a server that has exited is left to the reply read next to report."""
            if p.stdin.closed:
                return
            try:
                p.stdin.write(json.dumps(message) + "\n")
                p.stdin.flush()
            except BrokenPipeError:  # the server exited: the empty reply read next says why
                with contextlib.suppress(BrokenPipeError):
                    p.stdin.close()

        def rpc(method, params):
            send({"jsonrpc": "2.0", "id": next(ids), "method": method, "params": params})
            reply = json.loads(p.stdout.readline() or "null") or {"error": exited()}
            if "error" in reply:
                raise RuntimeError(f"terrio mcp {method}: {reply['error']}")
            return reply["result"]

        rpc("initialize", {"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "perf_matrix", "version": "1"}})
        send({"jsonrpc": "2.0", "method": "notifications/initialized"})

        def call(name, args):
            r = rpc("tools/call", {"name": name, "arguments": {"args": args}})
            text = "".join(c.get("text", "") for c in r["content"])
            if r.get("isError"):
                lines = text.strip().splitlines()
                if lines and lines[-1].startswith(f"(terrio {name} failed"):  # the server's note: the reason is above
                    lines.pop()
                raise RuntimeError(f"terrio mcp {name}: {lines[-1][:300] if lines else 'failed'}")
            return text

        def close():
            if not peak:  # once: a second call returns the first's peak memory or raises its error
                p.stdin.close()
                _, status, usage = os.wait4(p.pid, 0)  # the server's rusage, with the commands it reaped
                p.returncode = os.waitstatus_to_exitcode(status)
                p.stdout.close()
                err.close()
                peak.append(RuntimeError(f"terrio mcp exit {p.returncode}") if p.returncode
                            else usage.ru_maxrss / (1024**2 if sys.platform == "darwin" else 1024))
            if isinstance(peak[0], RuntimeError):
                raise peak[0]
            return peak[0]

        return call, close

    @classmethod
    def reader(cls, tool: str, access: str, meta: dict):
        """terrio's command as a tool call on a warm session; GDAL's program as `Cli`'s.

        Args:
            tool: `terrio` or `gdal`.
            access: The command.
            meta: What `meta` returned for the fixture.

        Returns:
            `(open, items, check, warm)`, as `Cli.reader`'s; terrio's item returns `(output, a
            function that closes the session and returns its peak memory in MB)`.
        """
        if tool != "terrio":
            return super().reader(tool, access, meta)
        _, _, compare, _ = super().reader(tool, access, meta)
        _, args, _, ext = cls.CASES[access]
        out, state = Path(meta["out"]), {}
        threads = os.environ.get("GDAL_NUM_THREADS", "1")
        fill = lambda args, src, dst=None: [a.format(src=src, dst=dst, threads=threads) for a in args]  # noqa: E731

        def warm(p):
            state["call"], state["close"] = cls.session()
            state["call"](cls.WARM[0][0], fill(cls.WARM[0][1:], p))

        def item(src):  # the call and its reply; the reply's text is parsed and written in `check`, untimed
            dst = out / f"{tool}-{os.getpid()}{ext}"
            state["text"] = state["call"](args[0], fill(args[1:], src, dst))
            return dst, state["close"]

        def check(done):
            if "{dst}" not in args:  # `info`, to standard output: the reply's text, one JSON document
                text = state["text"].lstrip()
                try:
                    doc, end = json.JSONDecoder().raw_decode(text)
                except json.JSONDecodeError as exc:
                    raise RuntimeError(f"terrio mcp {args[0]}: no JSON document in the reply ({exc}): {text[-200:]!r}") from exc
                # Standard error follows: a `terrio: warning:` line is what `cli` leaves in its standard
                # error; anything else, or the server's note of a cut text, is not `info`'s output.
                if rest := [x for x in text[end:].splitlines() if x.strip() and not x.startswith("terrio: warning:")]:
                    raise RuntimeError(f"terrio mcp {args[0]}: more than the JSON document: {rest[0][:200]!r}")
                done[0].write_text(json.dumps(doc))
            return compare(done)

        return (lambda p: p), [item], check, ((lambda p: p), warm)


class McpVector(Mcp, CliVector):
    """`CliVector`'s command as a tool call to terrio's MCP server, as `Mcp`'s."""


FORMATS["cli"], FORMATS["cli-vector"] = Cli, CliVector
FORMATS["mcp"], FORMATS["mcp-vector"] = Mcp, McpVector
_CLI_PATHS = [
    "crates/terrio-cli/src/main.rs",
    "crates/terrio-cli/src/lib.rs",
    "crates/terrio-cli/src/cmd/mod.rs",
    "python/src/cli.rs",  # `cli_main`, the command line in the extension module
    "python/python/terrio/__main__.py",
    "python/python/terrio/__init__.py",  # imported by `python -m terrio`: part of every start
]
# The readers' and writers' Rust files the commands run, without the Python bindings' they skip
def _crates(*formats: str) -> list[str]:
    """The Rust source paths of `formats`, which a CLI command runs as well.

    Args:
        *formats: Format names in `PATHS`.

    Returns:
        Their `crates/` entries.
    """
    return [p for f in formats for p in PATHS[f] if p.startswith("crates/")]
PATHS["cli"] = [
    *_CLI_PATHS,
    "crates/terrio-cli/src/cmd/info.rs",
    "crates/terrio-cli/src/cmd/translate.rs",
    "crates/terrio-cli/src/cmd/convert.rs",
    "crates/terrio-cli/src/cmd/rasterout.rs",  # the raster output options of translate and convert
    "crates/terrio/src/info.rs",  # what `info --json` prints
    *_crates("geotiff", "geotiff-write"),
]
PATHS["cli-vector"] = [*_CLI_PATHS, "crates/terrio-cli/src/cmd/convert.rs", "crates/terrio-cli/src/cmd/vector_opts.rs",
                       *_crates("flatgeobuf", "geopackage-write")]
# The server and how it is started. The commands' own files select `cli` and `cli-vector`, not
# these: an `mcp` row is read against its `cli` twin for the cost of the MCP layer, which only these
# files change.
PATHS["mcp"] = PATHS["mcp-vector"] = ["crates/terrio-cli/src/mcp.rs", "crates/terrio-cli/src/lib.rs", "python/src/cli.rs",
                                      "python/python/terrio/__init__.py", "python/python/terrio/__main__.py"]


# =============================================================================================
# Real data: public files, downloaded once into the fixture directory, read as the fixtures of
# their format are.


def fetch(path: Path, url: str, size: int, sha256: str) -> None:
    """Downloads a public file once, refusing one that is not the pinned file.

    Args:
        path: The fixture's path: a file already there is checked, not downloaded again.
        url: Where the file is downloaded from.
        size: The file's size in bytes.
        sha256: The SHA-256 of its bytes, in hexadecimal.

    Raises:
        ValueError: If the download's size or SHA-256 is not the pinned one (nothing is kept), or
            the file already there is not the pinned one (delete it to download it again).
    """
    import hashlib
    import urllib.request

    def check(file):
        h = hashlib.sha256()
        with open(file, "rb") as f:
            while piece := f.read(1 << 20):
                h.update(piece)
        got = (file.stat().st_size, h.hexdigest())
        if got != (size, sha256):
            raise ValueError(f"{url}: {got[0]} bytes with SHA-256 {got[1]} in {file}, not the pinned {size} bytes with {sha256}")

    def write(tmp):
        with urllib.request.urlopen(url, timeout=60) as r, open(tmp, "wb") as f:
            while piece := r.read(1 << 20):
                f.write(piece)
                if f.tell() > size:  # stop: not the pinned file
                    raise ValueError(f"{url}: more than the pinned {size} bytes")
        check(tmp)

    if path.exists():
        check(path)
        return
    print(f"{path.name}: downloading {size >> 20} MB from {url}", flush=True)
    publish(path, write)


class GeoTiffReal(GeoTiff):
    """Public GeoTIFFs, read as the GeoTIFF fixtures are, and also each band's mask (`masks`).

    A Sentinel-2 L2A red band (B04) of a tile the satellite's swath covers by 40%, nodata 0
    elsewhere; two COGs GDAL makes from it: a sparse one, which leaves the blocks holding only
    nodata out of the file, and one whose nodata becomes an internal mask band; and a USGS 30 m DEM
    stored big-endian, in strips, not square, without nodata (its mask is all valid). Reference:
    GDAL 3.13.3.
    """

    # name: (URL, size in bytes, SHA-256)
    DOWNLOADS = {
        "s2_b04_nodata": (
            "https://sentinel-cogs.s3.us-west-2.amazonaws.com/sentinel-s2-l2a-cogs/31/U/ER/2024/7/S2B_31UER_20240730_0_L2A/B04.tif",
            87_106_242, "9c6c2381b3340f65f08e1e6f8dfe4784a3b08581bf04e091fa05efbe60a01d9b"),
        "dem_i16_big_endian": (
            "https://download.osgeo.org/geotiff/samples/usgs/m30dem.tif",
            5_526_132, "b97f296164c39c4aab362a128eff05dea639341d9d6fce515b7bb20396a6ff6f"),
    }
    # name: (the download's object in its public bucket, its ETag), read by `--source s3-public`
    S3_PUBLIC = {
        "s2_b04_nodata": ("s3://sentinel-cogs/sentinel-s2-l2a-cogs/31/U/ER/2024/7/S2B_31UER_20240730_0_L2A/B04.tif",
                          '"8abd005a4c7522709f5564256c93b5e5-11"'),
    }
    # name: (the download GDAL's COG driver translates, `gdal.Translate`'s options)
    DERIVED = {
        "s2_b04_sparse": ("s2_b04_nodata", {"creationOptions": ["COMPRESS=DEFLATE", "PREDICTOR=2", "BLOCKSIZE=512", "SPARSE_OK=TRUE",
                                                                "OVERVIEW_RESAMPLING=AVERAGE"]}),
        # band 1's nodata mask written as an internal mask band, without nodata
        "s2_b04_mask": ("s2_b04_nodata", {"maskBand": "mask,1", "noData": "none", "creationOptions": [
            "COMPRESS=DEFLATE", "PREDICTOR=2", "BLOCKSIZE=512", "OVERVIEW_RESAMPLING=AVERAGE"]}),
    }
    # name: (codec, dtype, layout)
    FIXTURES = {
        "s2_b04_nodata": ("DEFLATE+p2", "uint16", "cog 1024/nodata 0/10980"),
        "s2_b04_sparse": ("DEFLATE+p2", "uint16", "cog 512/sparse/10980"),
        "s2_b04_mask": ("DEFLATE+p2", "uint16", "cog 512/mask band/10980"),
        "dem_i16_big_endian": ("NONE", "int16", "strip/big-endian/1479x1863"),
    }
    ACCESS = [*GeoTiff.ACCESS, "masks"]

    @staticmethod
    def axes(name: str) -> dict:
        """The values of the matrix's axes for a fixture.

        Args:
            name: The fixture's name.

        Returns:
            Its `codec`, `dtype` and `layout`.
        """
        return dict(zip(("codec", "dtype", "layout"), GeoTiffReal.FIXTURES[name], strict=True))

    @staticmethod
    def make(out: Path) -> None:
        """Downloads the files that are not there yet, makes the derived ones and the warm-up file.

        Args:
            out: The directory of the format's fixtures.
        """
        from osgeo import gdal

        gdal.UseExceptions()
        for name, spec in GeoTiffReal.DOWNLOADS.items():
            fetch(out / f"{name}.tif", *spec)
        for name, (src, opts) in GeoTiffReal.DERIVED.items():
            publish(out / f"{name}.tif", lambda tmp, src=src, opts=opts: gdal.Translate(str(tmp), str(out / f"{src}.tif"), format="COG", **opts))
        publish(out / "_warmup.tif", lambda tmp: gdal.Translate(str(tmp), str(out / "s2_b04_nodata.tif"), srcWin=[0, 0, 256, 256], creationOptions=["COMPRESS=DEFLATE", "TILED=YES"]))

    @staticmethod
    def reader(tool: str, access: str, meta: dict):
        """How a tool reads a fixture: as a GeoTIFF fixture, or every band's mask for `masks`.

        terrio reads the masks with `read_masks`, GDAL with each band's `GetMaskBand`: 255 valid, 0 not.

        Args:
            tool: `terrio` or `gdal`.
            access: The access pattern.
            meta: What `meta` returned for the fixture.

        Returns:
            As `GeoTiff.reader`.
        """
        if access != "masks":
            return GeoTiff.reader(tool, access, meta)
        open_, _, check, _ = GeoTiff.reader(tool, "full", meta)
        if tool == "terrio":

            def masks(ds):
                return ds.read_masks()
        else:
            import numpy as np

            def masks(ds):
                return np.stack([ds.GetRasterBand(b).GetMaskBand().ReadAsArray() for b in range(1, ds.RasterCount + 1)])

        return open_, [masks], check, (open_, masks)  # the mask code's first use counts as `init`


FORMATS["geotiff-real"] = GeoTiffReal
PATHS["geotiff-real"] = PATHS["geotiff"]


class GeoParquetReal(GeoParquet):
    """A public GeoParquet file, read as the GeoParquet fixtures are.

    Estonia's building footprints of the Google-Microsoft Open Buildings by VIDA (Source
    Cooperative): 737,334 polygons in WGS 84, each with `bf_source` "microsoft" (the column has no
    other value), GeoParquet 1.1 with a covering bbox column, rows clustered in space, Snappy, row
    groups of 5,000 rows. Reference: GDAL 3.13.3.
    """

    # name: (URL, size in bytes, SHA-256)
    DOWNLOADS = {
        "buildings_est": (
            "https://data.source.coop/vida/google-microsoft-open-buildings/geoparquet/by_country/country_iso=EST/EST.parquet",
            100_824_895, "f1da47d6fc2fcc207339c508232c50ae11caf4fa6742caeb381109c30df025f6"),
    }
    # name: (the download's object in its public bucket, its ETag), read by `--source s3-public`
    S3_PUBLIC = {
        "buildings_est": ("s3://us-west-2.opendata.source.coop/vida/google-microsoft-open-buildings/geoparquet/by_country/country_iso=EST/EST.parquet",
                          '"b43d53a776451b6cfc3cf6367f97bb71-13"'),
    }
    # name: (codec, dtype, layout)
    FIXTURES = {"buildings_est": ("WKB/SNAPPY", "polygon", "rg 5000/bbox/clustered")}
    EXTENT = (21.811368210735864, 57.52128950216659, 28.20660017454815, 59.6279495684748)  # the file's `geo` bbox
    COLUMNS = ["area_in_meters", "bf_source"]
    # 1% of the buildings; every row group holds smaller ones, so statistics prune none
    WHERE_COLUMN, WHERE_BELOW = "area_in_meters", 5.2
    WHERE = f"{WHERE_COLUMN} < {WHERE_BELOW}"

    @staticmethod
    def axes(name: str) -> dict:
        """The values of the matrix's axes for a fixture.

        Args:
            name: The fixture's name.

        Returns:
            Its `codec`, `dtype` and `layout`.
        """
        return dict(zip(("codec", "dtype", "layout"), GeoParquetReal.FIXTURES[name], strict=True))

    @staticmethod
    def make(out: Path) -> None:
        """Downloads the files that are not there yet, and makes the warm-up file.

        Args:
            out: The directory of the format's fixtures.
        """
        from osgeo import gdal

        gdal.UseExceptions()
        for name, spec in GeoParquetReal.DOWNLOADS.items():
            fetch(out / f"{name}.parquet", *spec)
        publish(out / "_warmup.parquet", lambda tmp: gdal.VectorTranslate(str(tmp), str(out / "buildings_est.parquet"), format="Parquet", limit=100))

    @classmethod
    def reader(cls, tool: str, access: str, meta: dict):
        """How a tool reads a fixture, as a GeoParquet fixture; the check sums `area_in_meters`.

        Args:
            tool: `terrio` or `gdal`.
            access: The access pattern.
            meta: What `meta` returned for the fixture.

        Returns:
            As `GeoParquet.reader`.
        """
        open_, items, _, warm = super().reader(tool, access, meta)

        def check(res):
            table = res[1] if isinstance(res, tuple) else res
            return float(table.column("area_in_meters").to_numpy().sum(dtype="float64")), table.num_rows

        return open_, items, check, warm


FORMATS["geoparquet-real"] = GeoParquetReal
PATHS["geoparquet-real"] = PATHS["geoparquet"]


class OsmPbf:
    """OpenStreetMap PBF extracts, downloaded once and pinned, read layer by layer.

    GDAL cannot write PBF, so the fixtures are Geofabrik's extracts of 1 January 2026, which stay
    published under their date (the `-latest` files change daily): Liechtenstein (3 MB) and
    Luxembourg (46 MB), both sorted by type then id, with zlib blobs. The warm-up file is GDAL's
    own `test.pbf` (autotest, v3.13.3). Both tools read the five layers of GDAL's OSM driver with
    its default `osmconf.ini`: terrio through `open_stream` (and `open_vector` for `eager`), GDAL
    through pyogrio's `read_arrow`, each layer in a fresh process. A PBF file has no index: a read
    counts the whole file as needed, an upper bound for the layers of a sorted file's first blocks
    (`points` needs its node blocks only). Reference: GDAL 3.13.3.
    """

    # name: (URL, size in bytes, SHA-256)
    DOWNLOADS = {
        "liechtenstein": ("https://download.geofabrik.de/europe/liechtenstein-260101.osm.pbf",
                          3_255_783, "38c281920dcf599754a1e58f399b88c35d18b40dff932bd4dd926aa1a79cda76"),
        "luxembourg": ("https://download.geofabrik.de/europe/luxembourg-260101.osm.pbf",
                       45_765_496, "d8f3e1dabb4d9d5489500c35432eb393089c32222cfff8cf50706852f0696a80"),
    }
    WARMUP = ("https://raw.githubusercontent.com/OSGeo/gdal/v3.13.3/autotest/ogr/data/osm/test.pbf",
              565, "61b0c092f157c8559c70758a042b71c19ffd2ae9b90ac98f4c92cfe1e7a12fba")
    FIXTURES = {name: spec[1] for name, spec in DOWNLOADS.items()}  # name: size in bytes
    LAYERS = ["points", "lines", "multipolygons", "multilinestrings", "other_relations"]
    # Each layer whole; two columns of `lines`; `multipolygons` read eagerly (`open_vector`).
    ACCESS = [*LAYERS, "columns", "eager"]
    COLUMNS = ["name", "highway"]
    EXT = ".osm.pbf"

    @classmethod
    def axes(cls, name: str) -> dict:
        """The values of the matrix's axes for a fixture.

        Args:
            name: The fixture's name.

        Returns:
            Its `codec`, `dtype` and `layout`.
        """
        return {"codec": "PBF/zlib", "dtype": "osm", "layout": f"sorted/{cls.FIXTURES[name] / 1e6:.0f} MB"}

    @classmethod
    def make(cls, out: Path) -> None:
        """Downloads the files that are not there yet, and the warm-up file.

        Args:
            out: The directory of the format's fixtures.
        """
        for name, spec in cls.DOWNLOADS.items():
            fetch(out / f"{name}{cls.EXT}", *spec)
        fetch(out / f"_warmup{cls.EXT}", *cls.WARMUP)

    @staticmethod
    def meta(path: Path, access: str) -> dict:
        """What a read of a fixture needs: the whole file, as PBF has no index (an upper bound).

        Args:
            path: The fixture.
            access: The access pattern.

        Returns:
            `need_bytes`.
        """
        return {"need_bytes": path.stat().st_size}

    @staticmethod
    def check(table) -> tuple[float, int]:
        """The sum of a read's OSM ids (`osm_id` and `osm_way_id`, text in both tools) and its rows.

        Args:
            table: A PyArrow table.

        Returns:
            `(sum, count)`; the sum is 0 when no id column is read (`columns`).
        """
        import pyarrow as pa
        import pyarrow.compute as pc

        ids = [c for c in ("osm_id", "osm_way_id") if c in table.column_names]
        return float(sum(pc.sum(pc.cast(table.column(c), pa.int64())).as_py() or 0 for c in ids)), table.num_rows

    @classmethod
    def reader(cls, tool: str, access: str, meta: dict):
        """How a tool reads a fixture in an access pattern.

        Args:
            tool: `terrio` or `gdal`.
            access: The access pattern.
            meta: What `meta` returned for the fixture.

        Returns:
            `(open, items, check, warm)`: `open(path)` opens the source, each item reads one part of
            it, `check` turns an item's result into `(sum, count)` after the timed read, and `warm` is the
            open and read of the warm-up file.
        """
        layer = "lines" if access == "columns" else "multipolygons" if access == "eager" else access
        columns = cls.COLUMNS if access == "columns" else None
        if tool == "terrio":
            import pyarrow as pa
            import terrio

            def open_(p):
                return p  # nothing is held between reads

            def read(p, layer, columns=None):
                if access == "eager":
                    return pa.table(terrio.open_vector(p, layers=[layer]).layers[0])
                return pa.table(terrio.open_stream(p, layer=layer, columns=columns))
        else:
            def open_(p):
                return _vsi(p)

            def read(p, layer, columns=None):
                return gdal_read_arrow(p, layer=layer, columns=columns)

        return open_, [lambda p: read(p, layer, columns)], cls.check, (open_, lambda p: read(p, layer))


FORMATS["osm"] = OsmPbf
PATHS["osm"] = [
    "crates/terrio/src/drivers/vector/osm*",
    "crates/terrio/src/drivers/vector/mod.rs",  # the eager read
    "crates/terrio/src/dataset.rs",  # `open_vector`, and `open_stream` of a URL
    "crates/terrio/src/stream/mod.rs",  # `open_stream`'s whole read (`crate::open_vector`): a PBF is not streamed
    "crates/terrio/src/arrow.rs",
    "crates/terrio/src/ops/simplify.rs",  # `open_ring` of way and relation polygons
    "python/src/ops.rs",  # `terrio.open_vector`
    "python/src/stream.rs",
    "python/src/vector.rs",
    "python/src/arrow.rs",
]


# =============================================================================================
# GeoPackage tiles, PNG and WebP


class GeoPackageTiles(GeoTiff):
    """GeoPackage tile pyramids (PNG, JPEG or WebP tiles) and PNG and WebP files, read as the GeoTIFF fixtures are.

    Every fixture is the same 4096 x 4096 RGB image (`terrain`, uint8), written by GDAL 3.13.3: a
    GeoPackage in EPSG:3857 tiled 256 x 256 on the raster's own grid (`TILING_SCHEME=CUSTOM`), with
    four lower zoom levels (average, 2x to 16x), or a single PNG or WebP file without georeferencing.
    A fixture's name holds its extension, as the files differ in type. Both tools read a GeoPackage's
    lower zoom levels as overviews.
    """

    # name: (driver, creation options, codec)
    FIXTURES = {
        "rgb_png_tiles.gpkg": ("GPKG", ["TILE_FORMAT=PNG", "TILING_SCHEME=CUSTOM"], "PNG"),
        "rgb_jpeg_tiles.gpkg": ("GPKG", ["TILE_FORMAT=JPEG", "TILING_SCHEME=CUSTOM"], "JPEG q75"),
        "rgb_webp_tiles.gpkg": ("GPKG", ["TILE_FORMAT=WEBP", "TILING_SCHEME=CUSTOM"], "WebP q75"),
        "rgb.png": ("PNG", [], "PNG"),
        "rgb_lossless.webp": ("WEBP", ["LOSSLESS=TRUE"], "WebP lossless"),
        "rgb.webp": ("WEBP", [], "WebP q75"),
    }
    EXT = ""  # in the fixture's name: the fixtures are of three file types
    SIZE = 4096

    @staticmethod
    def warmup_ext(src: str) -> str:
        """The extension of the warm-up file read before a fixture.

        Args:
            src: The fixture's path or URL.

        Returns:
            The fixture's own extension, so the warm-up initializes the same reader.
        """
        return Path(src).suffix

    @staticmethod
    def axes(name: str) -> dict:
        """The values of the matrix's axes for a fixture.

        Args:
            name: The fixture's name.

        Returns:
            Its `codec`, `dtype` and `layout`.
        """
        driver, _, codec = GeoPackageTiles.FIXTURES[name]
        return {"codec": codec, "dtype": "uint8", "layout": "tiles 256/5 zoom levels/3b" if driver == "GPKG" else "file/3b"}

    @staticmethod
    def make(out: Path) -> None:
        """Writes the fixtures that are not there yet, and a warm-up file of each extension.

        Args:
            out: The directory of the format's fixtures.
        """
        import numpy as np
        from osgeo import gdal

        gdal.UseExceptions()

        def image(size):
            mem = gdal.GetDriverByName("MEM").Create("", size, size, 3)
            mem.SetGeoTransform((0, 10, 0, 6000000, 0, -10))
            mem.SetProjection("EPSG:3857")
            for b, v in enumerate(terrain(np, size, 3, "uint8")):
                mem.GetRasterBand(b + 1).WriteArray(v)
            return mem

        def write(tmp, src, driver, opts):
            with gdal.config_option("GDAL_PAM_ENABLED", "NO"):  # no .aux.xml beside a PNG or WebP
                gdal.Translate(str(tmp), src, format=driver, creationOptions=opts)
            if driver == "GPKG" and src.RasterXSize > 256:  # the warm-up file is one tile
                # The tile format again, or GDAL writes the lower levels' opaque tiles as JPEG (AUTO).
                with gdal.OpenEx(str(tmp), gdal.OF_RASTER | gdal.OF_UPDATE, open_options=[o for o in opts if o.startswith("TILE_FORMAT=")]) as ds:
                    ds.BuildOverviews("AVERAGE", [2, 4, 8, 16])

        warm = image(256)
        for ext, driver in ((".gpkg", "GPKG"), (".png", "PNG"), (".webp", "WEBP")):
            publish(out / f"_warmup{ext}", lambda tmp, driver=driver: write(tmp, warm, driver, []))
        src = None
        for name, (driver, opts, _) in GeoPackageTiles.FIXTURES.items():
            path = out / name
            if path.exists():
                continue
            src = src or image(GeoPackageTiles.SIZE)
            publish(path, lambda tmp, driver=driver, opts=opts: write(tmp, src, driver, opts))
            print(f"{path.name}: {path.stat().st_size >> 20} MB", flush=True)

    @staticmethod
    def meta(path: Path, access: str) -> dict | None:
        """What a read of a fixture needs: a file's size, or the tiles it touches.

        For a GeoPackage, the bytes of the tile blobs of the zoom level read (the highest, or the
        one nearest a decimation by 8 for `overview`) that the windows touch, each counted once. For
        a PNG or WebP file, the file: an upper bound for a window, whose rows need only be decoded
        down to the window's last. Tile (0, 0) is assumed to start at the raster's origin, as in the
        fixtures `make` writes (`TILING_SCHEME=CUSTOM`); another tiling, such as
        `GoogleMapsCompatible`, would be counted wrong.

        Args:
            path: The fixture.
            access: The access pattern.

        Returns:
            `size`, `xsize`, `ysize` and `need_bytes`, or `None` when the access does not apply
            (`overview` of a file without zoom levels).
        """
        import sqlite3

        size = GeoPackageTiles.SIZE
        m = {"size": size, "xsize": size, "ysize": size}
        if path.suffix != ".gpkg":
            return None if access == "overview" else {**m, "need_bytes": path.stat().st_size}
        db = sqlite3.connect(path.resolve().as_uri() + "?mode=ro", uri=True)
        try:
            (table,) = db.execute("SELECT table_name FROM gpkg_contents WHERE data_type = 'tiles'").fetchone()
            # zoom level -> (tile width, tile height, the level's pixel in the highest level's pixels)
            levels = {z: (tw, th, px) for z, tw, th, px in db.execute(
                "SELECT zoom_level, tile_width, tile_height, pixel_x_size FROM gpkg_tile_matrix WHERE table_name = ?", (table,))}
            top = max(levels)
            levels = {z: (tw, th, px / levels[top][2]) for z, (tw, th, px) in levels.items()}
            z = min(levels, key=lambda z: abs(levels[z][2] - 8)) if access == "overview" else top
            tw, th, f = levels[z]
            blobs = {(c, r): n for c, r, n in db.execute(
                f'SELECT tile_column, tile_row, length(tile_data) FROM "{table}" WHERE zoom_level = ?', (z,))}
        finally:
            db.close()
        wins = {"window": windows(size, 1), "windows16": windows(size, 16), "threads4": windows(size, 16)}.get(access, [(0, 0, size, size)])
        seen = set()
        for x, y, w, h in wins:
            # the level pixels the window covers: [x0, x1) by [y0, y1)
            x0, y0, x1, y1 = math.floor(x / f), math.floor(y / f), math.ceil((x + w) / f), math.ceil((y + h) / f)
            seen |= {(c, r) for r in range(y0 // th, (y1 - 1) // th + 1) for c in range(x0 // tw, (x1 - 1) // tw + 1)}
        return {**m, "need_bytes": sum(blobs.get(t, 0) for t in seen)}


FORMATS["geopackage-tiles"] = GeoPackageTiles
PATHS["geopackage-tiles"] = [
    "crates/terrio/src/drivers/gpkg.rs",
    "crates/terrio/src/drivers/sqlite.rs",
    "crates/terrio/src/drivers/sqlite_edit.rs",  # `gpkg::read`'s consistent open
    "crates/terrio/src/drivers/vector/gpkg_read.rs",  # the tables of a GeoPackage
    "crates/terrio/src/drivers/mod.rs",  # the reads' dispatch
    "crates/terrio/src/drivers/common.rs",  # the raster and CRS a GeoPackage read builds
    "crates/terrio/src/drivers/nodata.rs",  # `apply_pam`: every read looks for a sidecar, though none is written
    "crates/terrio/src/drivers/png.rs",
    "crates/terrio/src/drivers/webp*",
    "crates/terrio/src/jpeg/*",
    "python/python/terrio/rio/*",
    "python/src/pixel.rs",
    "python/src/raster.rs",
]


class WarpedVrt(GeoTiff):
    """A warped VRT over a mosaic VRT of a GeoTIFF, read as rows of small tiles by 1 to 8 threads (#1561).

    The source is a 14400 x 7200 RGB uint8 GeoTIFF in EPSG:4326 (two copies of `terrain` side by
    side), LZW, each band in its own plane, stored in one-row strips (GDAL's default), strips of
    128 rows or 256 x 256 tiles. GDAL 3.13.3 writes a mosaic VRT of it (`gdalbuildvrt -r
    bilinear`) and a warped VRT of the mosaic in EPSG:3857 (`gdalwarp -of VRT -r bilinear`), the
    fixture. A tile generator's reads: rows of 235 x 235 windows through one handle (`tiles`), or N
    threads with a handle each taking every N-th row (`threadsN`), each window warping its source
    footprint. Both tools read the same VRT files. terrio warps with its default, grid-invariant
    sampling, so about a third of its values differ from GDAL's by a few levels: the report lists
    these cases as differing, with their times.
    """

    # name: the source's block layout, as GDAL creation options
    FIXTURES = {
        "rgb_lzw_band_strip1": [],
        "rgb_lzw_band_strip128": ["BLOCKYSIZE=128"],
        "rgb_lzw_band_tiled256": ["TILED=YES"],
    }
    # The rows through one handle; N threads each with a handle, taking every N-th row (`THREAD_COUNTS`).
    ACCESS = ["tiles", "threads4"]
    EXT = ".vrt"
    SOURCES = ["local"]
    SRC = (14400, 7200)  # the source's width and height: 1/120 degree pixels
    TILE, ROWS, PER_ROW = 235, 8, 12

    @staticmethod
    def axes(name: str) -> dict:
        """The values of the matrix's axes for a fixture.

        Args:
            name: The fixture's name.

        Returns:
            Its `codec`, `dtype` and `layout`.
        """
        return {"codec": "LZW", "dtype": "uint8", "layout": f"warped vrt/{name.rsplit('_', 1)[1]}/band/3b"}

    @staticmethod
    def make(out: Path) -> None:
        """Writes the fixtures that are not there yet (each a source, its mosaic VRT and its warped VRT) and a warm-up VRT.

        The VRTs name their sources by absolute path: a fixture is staged in a directory of its own
        before it is published beside them.

        Args:
            out: The directory of the format's fixtures.
        """
        import numpy as np
        from osgeo import gdal

        gdal.UseExceptions()
        out = out.resolve()

        def source(width, height):
            mem = gdal.GetDriverByName("MEM").Create("", width, height, 3)
            mem.SetGeoTransform((-180, 120 / width, 0, 65, 0, -60 / height))
            mem.SetProjection("EPSG:4326")
            half = terrain(np, height, 3, "uint8")  # a square: the image is two of it side by side
            for b in range(3):
                for x in range(0, width, height):
                    mem.GetRasterBand(b + 1).WriteArray(half[b][:, : width - x], x, 0)
            return mem

        def write(name, mem, opts):
            src, merged, path = out / f"{name}_src.tif", out / f"{name}_merged.vrt", out / f"{name}.vrt"
            publish(src, lambda tmp: gdal.Translate(str(tmp), mem, format="GTiff", creationOptions=["COMPRESS=LZW", "INTERLEAVE=BAND", "PHOTOMETRIC=RGB", *opts]).Close())
            publish(merged, lambda tmp: gdal.BuildVRT(str(tmp), [str(src)], resampleAlg="bilinear").Close())
            publish(path, lambda tmp: gdal.Warp(str(tmp), str(merged), format="VRT", dstSRS="EPSG:3857", resampleAlg="bilinear").Close())
            return path

        write("_warmup", source(512, 256), [])
        mem = None
        for name, opts in WarpedVrt.FIXTURES.items():
            if (out / f"{name}.vrt").exists():
                continue
            mem = mem or source(*WarpedVrt.SRC)
            path = write(name, mem, opts)
            print(f"{path.name}: {(out / f'{name}_src.tif').stat().st_size >> 20} MB source", flush=True)

    @staticmethod
    def rows(meta: dict) -> list[list[tuple[int, int, int, int]]]:
        """The rows of tiles read: `ROWS` rows spread over the raster, each `PER_ROW` adjacent tiles across its middle.

        Args:
            meta: What `meta` returned for the fixture.

        Returns:
            Each row's windows, `(x, y, width, height)`.
        """
        t, xsize, ysize = WarpedVrt.TILE, meta["xsize"], meta["ysize"]
        x0 = (xsize - WarpedVrt.PER_ROW * t) // 2
        ys = [int((r + 0.5) * (ysize - t) / WarpedVrt.ROWS) for r in range(WarpedVrt.ROWS)]
        return [[(x0 + i * t, y, t, t) for i in range(WarpedVrt.PER_ROW)] for y in ys]

    @staticmethod
    def meta(path: Path, access: str) -> dict:
        """What the reads need: the source's blocks under the windows' source footprints.

        A window's footprint is the source pixels its edge maps to (every 8 pixels, through GDAL's
        transformer from the warped VRT to the source), widened by the bilinear kernel's pixel;
        each block it touches counts once, in each band.

        Args:
            path: The fixture.
            access: The access pattern.

        Returns:
            `size`, `xsize`, `ysize` and `need_bytes`.
        """
        from osgeo import gdal

        gdal.UseExceptions()
        ds = gdal.Open(str(path))
        src = gdal.Open(str(path.with_name(path.stem + "_src.tif")))
        m = {"size": min(ds.RasterXSize, ds.RasterYSize), "xsize": ds.RasterXSize, "ysize": ds.RasterYSize}
        to_src = gdal.Transformer(src, ds, [])
        need, seen = 0, set()
        for x, y, w, h in (win for row in WarpedVrt.rows(m) for win in row):
            xs, ys = [*range(0, w, 8), w], [*range(0, h, 8), h]  # every 8 pixels, and the far edge
            edge = [(x + i, y + j) for i in xs for j in (0, h)] + [(x + i, y + j) for i in (0, w) for j in ys]
            pts = [p for ok, p in (to_src.TransformPoint(1, px, py) for px, py in edge) if ok]
            x0, x1 = max(0, math.floor(min(p[0] for p in pts)) - 1), min(src.RasterXSize, math.ceil(max(p[0] for p in pts)) + 1)
            y0, y1 = max(0, math.floor(min(p[1] for p in pts)) - 1), min(src.RasterYSize, math.ceil(max(p[1] for p in pts)) + 1)
            for b in range(1, src.RasterCount + 1):
                band = src.GetRasterBand(b)
                bw, bh = band.GetBlockSize()
                for by in range(y0 // bh, (y1 - 1) // bh + 1):
                    for bx in range(x0 // bw, (x1 - 1) // bw + 1):
                        off = band.GetMetadataItem(f"BLOCK_OFFSET_{bx}_{by}", "TIFF")
                        if off is not None and off not in seen:
                            seen.add(off)
                            need += int(band.GetMetadataItem(f"BLOCK_SIZE_{bx}_{by}", "TIFF") or 0)
        return {**m, "need_bytes": need}

    @staticmethod
    def reader(tool: str, access: str, meta: dict):
        """How a tool reads a fixture: each item a row of tiles, its windows' bands one after another.

        Args:
            tool: `terrio` or `gdal`.
            access: The access pattern.
            meta: What `meta` returned for the fixture.

        Returns:
            `(open, items, check, warm)`, as `GeoTiff.reader`'s.
        """
        import numpy as np

        open_, _, check, warm = GeoTiff.reader(tool, "window", meta)
        if tool == "terrio":
            from terrio.rio.windows import Window

            def win(ds, w):
                return ds.read(window=Window(*w))
        else:

            def win(ds, w):
                return ds.ReadAsArray(*w)

        items = [lambda ds, row=row: np.concatenate([win(ds, w) for w in row]) for row in WarpedVrt.rows(meta)]
        return open_, items, check, warm


FORMATS["warped-vrt"] = WarpedVrt
PATHS["warped-vrt"] = [
    "crates/terrio/src/ops/vrt*",
    "crates/terrio/src/ops/warp*",
    "crates/terrio/src/ops/mod.rs",  # the warp's shared grid and resampling code
    "crates/terrio/src/crs.rs",
    "crates/terrio-crs/src/*",
    "crates/terrio/src/resampled_read.rs",
    "crates/terrio/src/cog.rs",
    "crates/terrio/src/geotiff.rs",
    "crates/terrio/src/tiff_*",
    "python/python/terrio/rio/*",
    "python/src/raster.rs",
]


# =============================================================================================
# Reprojection of xarray arrays, against rioxarray and odc-geo


def compare_arrays(out, ref, tol: float) -> dict:
    """A DataArray reprojected by terrio or odc-geo against rioxarray's, pixel by pixel.

    The shape, type and pixel centres (to 1e-6 pixel) must match. NaN agrees with NaN. Each tool
    rounds the edge of the source's footprint its own way: pixels that are NaN in one array only
    count as differing, and as beyond the tolerance when they are more than 1 in 100,000.

    Args:
        out: The tool's output, a DataArray.
        ref: rioxarray's.
        tol: The largest difference a pixel may have.

    Returns:
        As `compare_raster`.
    """
    import numpy as np

    res = {"n": int(ref.size), "tol": tol, "mismatch": ""}
    if (out.shape, out.dtype) != (ref.shape, ref.dtype):
        res["mismatch"] = f"{out.dtype} {out.shape} vs {ref.dtype} {ref.shape}"
    else:
        for dim, ref_dim in zip(out.dims, ref.dims, strict=True):  # odc-geo names them after the CRS
            centres, expected = out[dim].values, ref[ref_dim].values
            if np.abs(centres - expected).max() > 1e-6 * abs(expected[1] - expected[0]):
                res["mismatch"] = "pixel centres"
    if res["mismatch"]:
        return {**res, "differing": res["n"], "beyond_tol": res["n"], "max_diff": math.inf}
    out, ref = out.values, ref.values
    edge = int(np.count_nonzero(np.isnan(out) != np.isnan(ref)))
    diff = np.nan_to_num(np.abs(out - ref), copy=False)
    return {**res, "differing": int(np.count_nonzero(diff)) + edge, "max_diff": float(diff.max()),
            "beyond_tol": int((diff > tol).sum()) + (edge if edge > res["n"] / 100_000 else 0)}


class XarrayReproject(_Operation):
    """Reprojection of a DataArray (#1843): `.terrio.reproject`, rioxarray's `.rio.reproject` and odc-geo's `xr_reproject`.

    The array is the operations' DEM mirrored to 8192 x 8192 pixels (float32, 268 MB), built
    before the timing, in memory or as dask chunks of 2048 x 2048 computed when read. Each tool
    warps it from UTM to WGS 84 with bilinear resampling onto the same grid: an array in memory
    (`numpy`), or a dask array whose result is averaged whole (`dask`) or over 512 x 512 pixels
    of its middle (`dask_window`), where a lazy tool warps those alone. The `gdal` tool is
    rioxarray, which computes a dask array whole. terrio and odc-geo warp it chunk by chunk.

    terrio runs GDAL 3.13's kernel with its default, grid-invariant sampling. GDAL's and terrio's
    coordinates are each within 0.125 pixel of the exact ones, which on this noisy DEM (a standard
    deviation of 20 from pixel to pixel) moves values by several units, hence the tolerance.

    Reference: rasterio with GDAL 3.13.3.
    """

    PEERS = ("odc_geo",)
    CASES = {"numpy": (10.0,), "dask": (10.0,), "dask_window": (10.0,)}  # access: (tolerance,)
    ACCESS = list(CASES)
    CHUNK = 2048
    compare = staticmethod(compare_arrays)

    @staticmethod
    def threads() -> int:
        """The threads a tool may use.

        Returns:
            `GDAL_NUM_THREADS`, or the CPUs of this process for `ALL_CPUS` (`--gdal-allcpus`).
        """
        n = os.environ.get("GDAL_NUM_THREADS", "1")
        return len(os.sched_getaffinity(0)) if n == "ALL_CPUS" else int(n)

    @staticmethod
    def meta(path: Path, access: str) -> dict:
        """What a reprojection reads: nothing from a file once the array is built.

        Args:
            path: The fixture.
            access: The case.

        Returns:
            `need_bytes` and the fixture's `path`.
        """
        return {"need_bytes": 0, "path": str(path)}

    @classmethod
    def source(cls, tool: str, access: str, path: str, size: int | None = None):
        """The array a tool reprojects, georeferenced through the tool's own accessor.

        Args:
            tool: `terrio`, `gdal` (rioxarray) or `odc_geo`, which reads rioxarray's CRS.
            access: The case: an array in memory, or a dask array.
            path: The DEM.
            size: The side of the corner of the DEM to mirror, for the warm-up (default: all of it).

        Returns:
            A DataArray in the DEM's CRS, its nodata NaN.
        """
        import numpy as np
        import xarray as xr

        ours = tool == "terrio"
        importlib.import_module("terrio.xarray" if ours else "rioxarray")
        with importlib.import_module("terrio.rio" if ours else "rasterio").open(path) as ds:
            tile, t, crs = ds.read(1)[:size, :size], ds.transform, ds.crs.to_wkt()
        xp = np
        if access != "numpy":
            import dask
            import dask.array as xp

            dask.config.set(scheduler="threads", num_workers=cls.threads())
            tile = xp.from_array(tile, chunks=cls.CHUNK)
        data = xp.block([[tile, tile[:, ::-1]], [tile[::-1], tile[::-1, ::-1]]])  # mirrored: no seams
        pixels = np.arange(data.shape[0]) + 0.5
        src = xr.DataArray(data, dims=("y", "x"), coords={"y": t.f + t.e * pixels, "x": t.c + t.a * pixels})
        for step, value in (("write_crs", crs), ("write_nodata", math.nan)):
            getattr(getattr(src, "terrio" if ours else "rio"), step)(value, inplace=True)
        return src

    @staticmethod
    def op(tool: str, access: str):
        """A tool's reprojection.

        Args:
            tool: `terrio`, `gdal` (rioxarray) or `odc_geo`.
            access: The case.

        Returns:
            `op(src)`, which returns the reprojected DataArray (`dask_window`: its middle), after
            computing its mean for the dask cases. terrio's and odc-geo's are still dask arrays.
        """
        grid_of = importlib.import_module("terrio.rio.warp" if tool == "terrio" else "rasterio.warp").calculate_default_transform
        if tool == "terrio":

            def warp(src, transform, shape):
                return src.terrio.reproject("EPSG:4326", transform=transform, shape=shape, resampling="bilinear")
        elif tool == "gdal":
            from rasterio.enums import Resampling

            def warp(src, transform, shape):
                return src.rio.reproject("EPSG:4326", transform=transform, shape=shape, resampling=Resampling.bilinear, num_threads=XarrayReproject.threads())
        else:
            from odc.geo.geobox import GeoBox
            from odc.geo.xr import xr_reproject

            def warp(src, transform, shape):
                # One GDAL thread unless told otherwise; dask's workers are the threads of its chunks
                kw = {"num_threads": XarrayReproject.threads()} if access == "numpy" else {"chunks": (XarrayReproject.CHUNK,) * 2}
                return xr_reproject(src, GeoBox(shape, transform, "EPSG:4326"), resampling="bilinear", **kw)

        def op(src):
            acc = src.terrio if tool == "terrio" else src.rio
            transform, width, height = grid_of(acc.crs, "EPSG:4326", src.shape[1], src.shape[0], *acc.bounds())
            out = warp(src, transform, (height, width))
            if access == "dask_window":
                y, x = max(0, (height - WIN) // 2), max(0, (width - WIN) // 2)
                out = out[y : y + WIN, x : x + WIN]
            if access != "numpy":
                out.mean().compute()
            return out

        return op

    @classmethod
    def reader(cls, tool: str, access: str, meta: dict):
        """How a tool reprojects the array, which is built here, before the timing.

        Args:
            tool: `terrio`, `gdal` (rioxarray) or `odc_geo`.
            access: The case.
            meta: What `meta` returned for the fixture.

        Returns:
            As `_Operation.reader`.
        """
        os.environ["TERRIO_GDAL_COMPAT"] = "3.13"
        src, small, run = cls.source(tool, access, meta["path"]), cls.source(tool, access, meta["path"], 256), cls.op(tool, access)

        def check(out):
            if tool == "gdal":
                return 0.0, out.size
            ref = cls.op("gdal", access)(cls.source("gdal", access, meta["path"]))
            c = cls.compare(out, ref, cls.CASES[access][-1])
            return float(c["beyond_tol"]), c["n"], c

        return (lambda p: src), [run], check, ((lambda p: small), run)


FORMATS["xarray-reproject"] = XarrayReproject
PATHS["xarray-reproject"] = [
    "crates/terrio/src/ops/warp*",
    "crates/terrio/src/crs.rs",
    "crates/terrio-crs/src/*",
    "python/python/terrio/rio/warp.py",
    "python/python/terrio/xarray/*",
    "python/src/ops.rs",
]


class StacCube(_Operation):
    """A time series of remote images as one cube: `open_stac`, xarray and dask.

    The cube is 6 dates of 2 bands of 2048 x 2048 uint16 pixels and a class band at half their
    resolution, one COG each, a corner of every date without data. terrio opens the items as dask
    chunks of one date and 512 x 512 pixels. The `gdal` tool reads the same chunks from the same
    files, in as many threads as dask has workers, and computes the result in NumPy: `zonal`, the
    mean NDVI of the pixels of two classes in 256 zones at each date; `time_mean`, a band's mean
    over the dates; `next_zone`, that mean on a grid of the next UTM zone (bilinear); `merge_days`, that mean
    with every two dates taken as two images of one day, the second one read where the first has no
    data; `windows`, 16 windows of 256 x 256 pixels in no order, one after another. It runs over
    HTTP, where a chunk's read waits for the server: `--latency-ms` sets for how long.

    Reference: GDAL 3.13.3.
    """

    DIR = "stac-cube"
    EXT = ".json"  # the items, their files beside them
    SOURCES = ["http"]
    FIXTURES = {"u16_6dates": (6, 2048)}  # dates, pixels a side
    CASES = {"zonal": (1e-6,), "time_mean": (1e-2,), "next_zone": (2.0,), "merge_days": (1e-2,), "windows": (0.0,)}  # access: (tolerance,)
    ACCESS = list(CASES)
    CHUNK, ZONE, WINDOW = 512, 128, 256
    CLASSES = (1, 2)
    NEXT_ZONE = (27600, 5016770)  # the upper left corner of a grid in EPSG:32632 that the images, turned by 4 degrees, nearly fill
    threads = staticmethod(XarrayReproject.threads)

    @staticmethod
    def axes(name: str) -> dict:
        """The values of the matrix's axes for a fixture.

        Args:
            name: The fixture's name.

        Returns:
            Its `codec`, `dtype` and `layout`.
        """
        return {"codec": "DEFLATE+p2", "dtype": "uint16", "layout": f"cog/{StacCube.FIXTURES[name][0]} dates"}

    @classmethod
    def make(cls, out: Path) -> None:
        """Writes the fixtures that are not there yet, and the warm-up cube, of one date.

        Args:
            out: The directory of the format's fixtures.
        """
        import numpy as np
        from osgeo import gdal

        gdal.UseExceptions()
        for name, (dates, size) in {"_warmup": (1, 256), **cls.FIXTURES}.items():
            path = out / f"{name}.json"
            if path.exists():
                continue
            bands = terrain(np, size, 2, "uint16")
            classes = np.add.outer(np.arange(size // 2), np.arange(size // 2)) // 50 % 4
            y, x = np.mgrid[0:size, 0:size]
            items = []
            for k in range(dates):
                assets = {}
                valid = x + y > size // 8 * (k + 1)
                for band, values, res in (("red", (bands[0] // 2 + 100 * k) * valid, 10), ("nir", (bands[1] + 1000) * valid, 10),
                                          ("scl", np.roll(classes, 37 * k, 0), 20)):
                    mem = gdal.GetDriverByName("MEM").Create("", *values.shape[::-1], 1, gdal.GDT_Byte if band == "scl" else gdal.GDT_UInt16)
                    mem.SetGeoTransform((500000, res, 0, 5000000, 0, -res))
                    mem.SetProjection("EPSG:32631")
                    mem.GetRasterBand(1).WriteArray(values)
                    if band != "scl":
                        mem.GetRasterBand(1).SetNoDataValue(0)
                    file = out / f"{name}-{k}-{band}.tif"
                    opts = ["COMPRESS=DEFLATE", "PREDICTOR=2", f"BLOCKSIZE={cls.CHUNK}", "OVERVIEWS=NONE"]
                    publish(file, lambda tmp, mem=mem: gdal.Translate(str(tmp), mem, format="COG", creationOptions=opts))
                    assets[band] = {"href": file.name, "type": "image/tiff; application=geotiff; profile=cloud-optimized",
                                    "proj:shape": list(values.shape), "proj:transform": [res, 0, 500000, 0, -res, 5000000]}
                items.append({"type": "Feature", "stac_version": "1.0.0", "id": f"{name}-{k}", "geometry": None, "bbox": None, "links": [],
                              "properties": {"datetime": f"2024-06-{k + 1:02}T00:00:00Z", "proj:code": "EPSG:32631"}, "assets": assets})
            publish(path, lambda tmp, items=items: Path(tmp).write_text(json.dumps(items)))  # last: with it the fixture is whole
            print(f"{path.name}: {sum(f.stat().st_size for f in out.glob(f'{name}-*.tif')) >> 20} MB", flush=True)

    @staticmethod
    def meta(path: Path, access: str) -> dict:
        """What a case reads: the files of its bands, or the share of them that the chunks `windows` touches are.

        Args:
            path: The items.
            access: The case.

        Returns:
            `need_bytes` and the items' `path`.
        """
        items = json.loads(path.read_text())
        sizes = [[(path.parent / a["href"]).stat().st_size for a in item["assets"].values()] for item in items]
        if access == "windows":
            n = StacCube.CHUNK
            touched = sum(math.prod((a + side - 1) // n - a // n + 1 for a, side in ((x, w), (y, h))) for _, x, y, w, h in StacCube.windows(items))
            need = sum(s[0] for s in sizes) * touched * n**2 // (len(items) * math.prod(items[0]["assets"]["red"]["proj:shape"]))
        else:
            need = sum(sum(s) if access == "zonal" else s[0] for s in sizes)
        return {"need_bytes": need, "path": str(path)}

    @classmethod
    def windows(cls, items: list[dict]) -> list[tuple[int, int, int, int, int]]:
        """The windows of `windows`, in no order.

        Args:
            items: The cube's items.

        Returns:
            The date, first column, first row, width and height of each.
        """
        import random

        rng, room = random.Random(1), items[0]["assets"]["red"]["proj:shape"][0] - cls.WINDOW
        return [(rng.randrange(len(items)), rng.randint(0, room), rng.randint(0, room), cls.WINDOW, cls.WINDOW) for _ in range(16)]

    @staticmethod
    def days(items: list[dict]) -> list[list[dict]]:
        """The images of each day of `merge_days`: every two dates, the later one first, as `make` gives it less data.

        Args:
            items: The cube's items.

        Returns:
            The items of each day, each read where those before it have no data.
        """
        return [items[k : k + 2][::-1] for k in range(0, len(items), 2)]

    @classmethod
    def op(cls, tool: str, access: str):
        """A tool's computation.

        Args:
            tool: `terrio` or `gdal`.
            access: The case.

        Returns:
            `op(items, base)`, which returns its result in memory, the items' files under `base`.
        """
        import numpy as np

        if tool == "terrio":
            import dask
            import terrio.xarray as txr
            import xarray

            dask.config.set(scheduler="threads", num_workers=cls.threads())

            def op(items, base):
                options = {}
                if access == "merge_days":
                    items = [{**i, "properties": {**i["properties"], "datetime": f"2024-06-{d + 1:02}T0{h}:00:00Z"}}
                             for d, day in enumerate(cls.days(items)) for h, i in enumerate(day)]
                    options = {"merge_days": True}
                elif access == "next_zone":
                    (x, y), side = cls.NEXT_ZONE, items[0]["assets"]["red"]["proj:shape"][0]
                    centres = {"y": y - 10 * np.arange(side) - 5.0, "x": x + 10 * np.arange(side) + 5.0}
                    grid = xarray.DataArray(np.broadcast_to(np.uint8(0), (side, side)), centres, ("y", "x"))
                    options = {"like": grid.terrio.write_crs("EPSG:32632"), "resampling": "bilinear"}
                items = [{**i, "assets": {b: {**a, "href": base + a["href"]} for b, a in i["assets"].items()}} for i in items]
                ds = txr.open_stac(items, ["red", "nir", "scl"] if access == "zonal" else ["red"],
                                   chunks={"time": 1, "y": cls.CHUNK, "x": cls.CHUNK}, masked=True, **options)
                if access in ("time_mean", "next_zone", "merge_days"):
                    return ds.red.mean("time").values
                if access == "windows":
                    return np.stack([ds.red.isel(time=t, y=slice(y, y + h), x=slice(x, x + w)).values for t, x, y, w, h in cls.windows(items)])
                ndvi = ((ds.nir - ds.red) / (ds.nir + ds.red)).where(ds.scl.isin(cls.CLASSES))
                x0, y0, side = float(ds.x[0]) - 5, float(ds.y[0]) + 5, cls.ZONE * 10
                corners = ((0, 0), (1, 0), (1, 1), (0, 1), (0, 0))
                zones = [{"type": "Polygon", "coordinates": [[(x0 + (c + dx) * side, y0 - (r + dy) * side) for dx, dy in corners]]}
                         for r in range(ds.sizes["y"] // cls.ZONE) for c in range(ds.sizes["x"] // cls.ZONE)]
                means = ndvi.terrio.write_crs("EPSG:32631").terrio.zonal_stats(zones, stats=["mean"])
                return means.sel(statistic="mean").transpose("time", "geometry").values
        else:
            from concurrent.futures import ThreadPoolExecutor

            from osgeo import gdal

            gdal.UseExceptions()

            def op(items, base):
                base = f"/vsicurl/{base}" if "://" in base else base
                size, n = items[0]["assets"]["red"]["proj:shape"][0], cls.CHUNK

                def read(k, band, x, y, w, h):
                    with gdal.Open(base + items[k]["assets"][band]["href"]) as ds:
                        if access == "next_zone":
                            (x0, y0), res = cls.NEXT_ZONE, 10
                            with gdal.Warp("", ds, format="VRT", dstSRS="EPSG:32632", outputBounds=(x0, y0 - size * res, x0 + size * res, y0),
                                           xRes=res, yRes=res, resampleAlg="bilinear") as warped:
                                v = warped.ReadAsArray(x, y, w, h)
                        else:
                            v = ds.ReadAsArray(x, y, w, h)
                    return v if band == "scl" else np.where(v == 0, np.nan, v.astype("float32"))

                def merged(d, *window):
                    first, *others = (items.index(i) for i in cls.days(items)[d])
                    v = read(first, "red", *window)
                    for k in others if np.isnan(v).any() else ():
                        v = np.where(np.isnan(v), read(k, "red", *window), v)
                    return v

                def ndvi(chunk):  # the sum and count of each zone
                    k, x, y = chunk
                    red, nir = read(k, "red", x, y, n, n), read(k, "nir", x, y, n, n)
                    scl = read(k, "scl", x // 2, y // 2, n // 2, n // 2).repeat(2, 0).repeat(2, 1)
                    v = np.where(np.isin(scl, cls.CLASSES), (nir - red) / (nir + red), np.nan).astype("float64")
                    v = v.reshape(n // cls.ZONE, cls.ZONE, n // cls.ZONE, cls.ZONE)
                    return np.nansum(v, (1, 3)), (~np.isnan(v)).sum((1, 3))

                if access == "windows":
                    return np.stack([read(k, "red", *w) for k, *w in cls.windows(items)])
                n = min(n, size)  # the warm-up's image is smaller than a chunk
                chunks = [(k, x, y) for k in range(len(cls.days(items) if access == "merge_days" else items)) for y in range(0, size, n) for x in range(0, size, n)]
                per = cls.ZONE if access == "zonal" else 1
                total = np.zeros((len(items) if access == "zonal" else 1, size // per, size // per))
                count = np.zeros(total.shape, "int64")
                with ThreadPoolExecutor(cls.threads()) as pool:
                    chunk = {"zonal": ndvi, "merge_days": lambda c: merged(*c, n, n)}.get(access, lambda c: read(c[0], "red", *c[1:], n, n))
                    parts = pool.map(chunk, chunks)
                    for (k, x, y), part in zip(chunks, parts, strict=True):
                        at = (k if access == "zonal" else 0, slice(y // per, (y + n) // per), slice(x // per, (x + n) // per))
                        part, valid = part if access == "zonal" else (np.nan_to_num(part), ~np.isnan(part))
                        total[at] += part
                        count[at] += valid
                with np.errstate(invalid="ignore"):
                    mean = total / count
                return mean.reshape(len(items), -1) if access == "zonal" else mean[0].astype("float32")

        return op

    @staticmethod
    def compare(out, ref, tol: float, edge: float = 0.0) -> dict:
        """terrio's result against GDAL's, value by value; NaN agrees with NaN alone.

        Args:
            out: terrio's result.
            ref: GDAL's.
            tol: The largest difference a value may have.
            edge: The share of the values that may be NaN in one result only or beyond `tol`: on the
                edge of a reprojected image, a mean can lack a date in one result only, as each tool
                rounds that edge its own way.

        Returns:
            As `compare_raster`.
        """
        import numpy as np

        res = {"n": int(ref.size), "tol": tol, "mismatch": ""}
        if out.shape != ref.shape:
            res["mismatch"] = f"{out.shape} vs {ref.shape}"
            return {**res, "differing": res["n"], "beyond_tol": res["n"], "max_diff": math.inf}
        nan_diff = int(np.count_nonzero(np.isnan(out) != np.isnan(ref)))
        if nan_diff > edge * ref.size:
            res["mismatch"] = "NaN"
            return {**res, "differing": res["n"], "beyond_tol": res["n"], "max_diff": math.inf}
        diff = np.nan_to_num(np.abs(out - ref))
        beyond = int((diff > tol).sum()) + nan_diff
        return {**res, "differing": int(np.count_nonzero(diff)) + nan_diff,
                "beyond_tol": beyond if beyond > edge * ref.size else 0, "max_diff": float(diff.max())}

    @classmethod
    def reader(cls, tool: str, access: str, meta: dict):
        """How a tool computes a case's result.

        Args:
            tool: `terrio` or `gdal`.
            access: The case.
            meta: What `meta` returned for the fixture.

        Returns:
            As `_Operation.reader`.
        """
        run, path = cls.op(tool, access), Path(meta["path"])
        items, small = (json.loads(p.read_text()) for p in (path, path.with_name("_warmup.json")))

        def check(out):
            if tool == "gdal":
                return 0.0, out.size
            c = cls.compare(out, cls.op("gdal", access)(items, f"{path.parent}/"), cls.CASES[access][-1],
                            edge=1e-5 if access == "next_zone" else 0.0)
            return float(c["beyond_tol"]), c["n"], c

        def base(src):
            return src.rsplit("/", 1)[0] + "/"

        return base, [lambda b: run(items, b)], check, (base, lambda b: run(small, b))


FORMATS["stac-cube"] = StacCube
PATHS["stac-cube"] = [
    "crates/terrio/src/cog.rs",
    "crates/terrio/src/ops/zonal*",
    "python/python/terrio/xarray/*",
    "python/src/raster.rs",
]


class GeoTiffLarge(GeoTiff):
    """A GeoTIFF larger than a capped worker's memory (`run --memory-max`): reads of bounded
    outputs (windows, threads, decimated) and a whole-file copy that must stream to fit.

    A GeoTIFF fixture's terrain tiled k x k times through a VRT, translated by GDAL's COG driver
    (reference: GDAL 3.13.3) with that fixture's options, as a BigTIFF. `translate` copies the
    whole file to a tiled DEFLATE GeoTIFF, local or cold, not over HTTP: terrio's `convert` against
    `gdal.Translate`, both with 512-pixel tiles and no predictor. GDAL writes the reference
    output once, untimed and uncapped, in a fresh process, kept beside the fixture for later cases
    and runs; after each terrio sample, the
    runner compares terrio's output with it as `GeoTiffWrite.compare` does, in a fresh process
    outside the cap, its pixels a row of tiles at a time.
    """

    # name: (the uint16 GeoTIFF fixture whose options and terrain are tiled, tiles per side)
    FIXTURES = {"u16_deflate_p2_32768": ("u16_deflate_p2", 8)}  # 2 GiB of pixels
    ACCESS = ["window", "windows16", "overview", "threads4", "translate"]
    OUTPUT_ACCESS = {"translate"}  # `check` compares the output with GDAL's: the worker hashes no values
    TRANSLATE = ["COMPRESS=DEFLATE", "TILED=YES", "BLOCKXSIZE=512", "BLOCKYSIZE=512"]  # GDAL's options of `translate`
    NO_REMOTE = {"translate"}  # not run over HTTP or S3 (a 2 GB copy through the test server); local and cold
    SUB = 128  # rows of a tile row whose differences are taken at once: 16 MiB of int32

    @staticmethod
    def meta(path: Path, access: str) -> dict | None:
        """What a case needs: as GeoTIFF's, or for `translate` GDAL's reference output, written now.

        Args:
            path: The fixture: a file, or a directory store (`ZarrLarge`'s).
            access: The access pattern.

        Returns:
            As `GeoTiff.meta`; for `translate`, the source, output directory and reference, `n`
            and `need_bytes` (every byte of the fixture).
        """
        if access != "translate":
            return GeoTiff.meta(path, access)
        from osgeo import gdal

        gdal.UseExceptions()
        ds = gdal.Open(str(path))
        import hashlib

        out = _writes_dir(path.parent)
        # Kept beside the fixture for every source and run: named after the source's size and
        # time, the options and GDAL's version, so a change writes a new one beside the old.
        size = sum(f.stat().st_size for f in _files(path))
        key = hashlib.sha256(f"{size} {path.stat().st_mtime_ns} {GeoTiffLarge.TRANSLATE} {gdal.__version__}".encode()).hexdigest()[:12]
        ref = path.with_name(f"_{path.stem}.translate-{key}.tif")
        if not ref.exists():
            # Older references stay: another run, with another GDAL, may be comparing with one.
            publish(ref, lambda tmp: _spawned(GeoTiffLarge.reference, str(path), str(tmp)))
        return {"src": str(path), "out": str(out), "ref": str(ref), "n": ds.RasterXSize * ds.RasterYSize * ds.RasterCount,
                "need_bytes": size, "gdal_out_bytes": ref.stat().st_size}

    @staticmethod
    def gdal_translate(src: str, dst: str, threads: str) -> None:
        """GDAL's copy: a tiled DEFLATE GeoTIFF.

        Args:
            src: The source path.
            dst: The output path.
            threads: GDAL's `NUM_THREADS`.
        """
        from osgeo import gdal

        gdal.UseExceptions()
        gdal.Translate(dst, src, format="GTiff", creationOptions=[*GeoTiffLarge.TRANSLATE, f"NUM_THREADS={threads}"])

    @classmethod
    def reference(cls, src: str, dst: str) -> None:
        """Writes GDAL's reference copy, untimed, every CPU: to `publish`'s staging path.

        Args:
            src: The source path.
            dst: Where to write it.
        """
        cls.gdal_translate(src, dst, "ALL_CPUS")

    @staticmethod
    def compare(path: Path, ref: Path) -> dict:
        """terrio's output against GDAL's: `GeoTiffWrite`'s grid and metadata checks, then every
        pixel, a row of GDAL's tiles at a time (each tile decoded once). `TRANSLATE` writes no
        overviews: the grid check refuses an output that has any, so only full resolution has
        pixels to compare.

        Args:
            path: terrio's output.
            ref: GDAL's output.

        Returns:
            As `GeoTiffWrite.compare`, tolerance 0.
        """
        import numpy as np
        from osgeo import gdal

        gdal.UseExceptions()
        a, b = gdal.Open(str(path)), gdal.Open(str(ref))
        c = {"tol": 0, "n": 0, "differing": 0, "beyond_tol": 0, "max_diff": 0.0, "sum_diff": 0.0, "mismatch": None}
        c["mismatch"] = GeoTiffWrite.grid_mismatch(a, b)
        if c["mismatch"]:
            return c  # no pixel to compare
        c["mismatch"] = GeoTiffWrite.metadata_mismatch(a, b)  # the pixels are compared all the same
        if any(a.GetRasterBand(i).DataType != b.GetRasterBand(i).DataType for i in range(1, a.RasterCount + 1)):
            return c  # values of another type: the mismatch says so
        w, h = a.RasterXSize, a.RasterYSize
        for i in range(1, a.RasterCount + 1):
            x, y = a.GetRasterBand(i), b.GetRasterBand(i)
            step = y.GetBlockSize()[1]
            for row in range(0, h, step):
                rows = min(step, h - row)
                xs, ys = x.ReadAsArray(0, row, w, rows), y.ReadAsArray(0, row, w, rows)
                for r in range(0, rows, GeoTiffLarge.SUB):
                    d = xs[r:r + GeoTiffLarge.SUB].astype("int32")  # uint16 differences fit
                    d -= ys[r:r + GeoTiffLarge.SUB]
                    np.abs(d, out=d)
                    k = int(np.count_nonzero(d))
                    c["n"] += d.size
                    c["differing"] += k
                    c["beyond_tol"] += k
                    c["max_diff"] = max(c["max_diff"], float(d.max()))
                    c["sum_diff"] += float(d.sum())
        return c

    @classmethod
    def compare_output(cls, dst: str, meta: dict) -> dict:
        """Compares terrio's copy with GDAL's reference and deletes it: run by the runner in a fresh
        process after the sample, untimed and uncapped, so the comparison's memory is not the cap's.

        Args:
            dst: terrio's copy.
            meta: The case's `meta`.

        Returns:
            As `compare`, with both outputs' sizes.
        """
        try:
            c = cls.compare(Path(dst), Path(meta["ref"]))
            return {**c, "out_bytes": Path(dst).stat().st_size, "gdal_out_bytes": meta["gdal_out_bytes"]}
        finally:
            Path(dst).unlink(missing_ok=True)

    @classmethod
    def reader(cls, tool: str, access: str, meta: dict):
        """How a tool reads a fixture: as GeoTIFF's, or for `translate` a copy of the whole file.

        Args:
            tool: `terrio` or `gdal`.
            access: The access pattern.
            meta: What `meta` returned for the fixture.

        Returns:
            As `GeoTiff.reader`; for `translate`, `check` deletes GDAL's output and returns `(0, n)`,
            and returns terrio's as a pending comparison, which the runner makes with
            `compare_output`.
        """
        if access != "translate":
            return GeoTiff.reader(tool, access, meta)
        out = Path(meta["out"])
        if tool == "terrio":
            import terrio

            def copy(src, dst):
                terrio.convert(src, str(dst), format="GTiff", compress="DEFLATE", tile_size=512)
        else:

            def copy(src, dst):
                cls.gdal_translate(src, dst, os.environ.get("GDAL_NUM_THREADS", "1"))

        def write(src, dst):
            try:
                copy(src, str(dst))
            except BaseException:
                dst.unlink(missing_ok=True)
                raise

        def warm(src):
            dst = out / f"warm-{os.getpid()}.tif"
            write(src, dst)
            dst.unlink()

        def item(src):
            dst = out / f"{tool}-{os.getpid()}.tif"
            write(src, dst)
            return dst

        def check(dst):
            if tool == "gdal":
                dst.unlink()
                return 0, meta["n"]
            # Compared by the runner after the sample (`compare_output`), outside the worker's cap.
            pending = {"tol": 0, "n": 0, "differing": 0, "beyond_tol": 0, "max_diff": 0.0, "sum_diff": 0.0, "mismatch": None}
            return 0, meta["n"], {**pending, "pending": str(dst)}

        return lambda src: src, [item], check, (lambda src: src, warm)

    @staticmethod
    def axes(name: str) -> dict:
        """The values of the matrix's axes for a fixture.

        Args:
            name: The fixture's name.

        Returns:
            Its `codec`, `dtype` and `layout`.
        """
        src, k = GeoTiffLarge.FIXTURES[name]
        axes = GeoTiff.axes(src)
        return {**axes, "layout": f"{axes['layout']}/{GeoTiff.FIXTURES[src][2] * k}"}

    @staticmethod
    def make(out: Path) -> None:
        """Writes the fixtures that are not there yet, through a VRT of their tile, and the warm-up file.

        Args:
            out: The directory of the format's fixtures.
        """
        from xml.sax.saxutils import escape

        import numpy as np
        from osgeo import gdal

        gdal.UseExceptions()
        warm = gdal.GetDriverByName("MEM").Create("", 256, 256, 1)
        warm.SetGeoTransform((0, 1, 0, 0, 0, -1))
        publish(out / "_warmup.tif", lambda tmp: gdal.Translate(str(tmp), warm, format="GTiff", creationOptions=["COMPRESS=DEFLATE", "TILED=YES"]))
        for name, (src, k) in GeoTiffLarge.FIXTURES.items():
            if (out / f"{name}.tif").exists():
                continue
            dtype, bands, size, compress, pred, layout, _, block = GeoTiff.FIXTURES[src]
            if (dtype, bands, layout) != ("uint16", 1, "cog") or block <= 0:
                raise ValueError(f"{src}: the tiled source must be a single-band uint16 COG fixture")
            opts = [f"COMPRESS={compress}", f"PREDICTOR={pred}", f"BLOCKSIZE={block}", "OVERVIEW_RESAMPLING=AVERAGE",
                    "BIGTIFF=YES", "NUM_THREADS=4"]
            with tempfile.TemporaryDirectory(dir=out) as work:  # the tile, gone once the COG is written
                tile = Path(work) / "tile.tif"  # the terrain once, uncompressed, which the VRT repeats
                mem = gdal.GetDriverByName("MEM").Create("", size, size, 1, gdal.GDT_UInt16)
                mem.GetRasterBand(1).WriteArray(terrain(np, size, 1, dtype)[0])
                gdal.Translate(str(tile), mem, format="GTiff", creationOptions=["TILED=YES"])
                sources = "".join(f'<SimpleSource><SourceFilename>{escape(str(tile))}</SourceFilename><SourceBand>1</SourceBand>'
                                  f'<SrcRect xOff="0" yOff="0" xSize="{size}" ySize="{size}"/><DstRect xOff="{i * size}" yOff="{j * size}" xSize="{size}" ySize="{size}"/></SimpleSource>'
                                  for j in range(k) for i in range(k))
                vrt = (f'<VRTDataset rasterXSize="{size * k}" rasterYSize="{size * k}"><SRS>EPSG:32631</SRS>'
                       f'<GeoTransform>500000, 10, 0, 5000000, 0, -10</GeoTransform>'
                       f'<VRTRasterBand dataType="UInt16" band="1">{sources}</VRTRasterBand></VRTDataset>')
                publish(out / f"{name}.tif", lambda tmp, vrt=vrt: gdal.Translate(str(tmp), vrt, format="COG", creationOptions=opts))
            print(f"{name}.tif: {(out / f'{name}.tif').stat().st_size >> 20} MB", flush=True)


FORMATS["geotiff-large"] = GeoTiffLarge


class ZarrLarge(Zarr):
    """A Zarr array larger than a capped worker's memory (`run --memory-max`): reads of bounded
    outputs (windows, threads), as Zarr's, without the whole array, and `geotiff-large`'s
    whole-file copy to a tiled DEFLATE GeoTIFF (`translate`, local or cold).

    `v3_zstd_u16`'s terrain tiled 8 x 8, written by zarr-python with that fixture's options: in
    chunks of 512 pixels, and in shards of 4096 pixels holding them.
    """

    FIXTURES = {
        "v3_zstd_u16_32768": (3, "uint16", 1, 32768, 512, None, "zstd"),  # 2 GiB of pixels
        "v3_shard4096_u16_32768": (3, "uint16", 1, 32768, 512, 4096, "zstd"),
    }
    ACCESS = ["window", "windows16", "threads4", "translate"]
    OUTPUT_ACCESS, NO_REMOTE = GeoTiffLarge.OUTPUT_ACCESS, GeoTiffLarge.NO_REMOTE
    TILE = Zarr.FIXTURES["v3_zstd_u16"][3]
    compare_output = GeoTiffLarge.compare_output

    @classmethod
    def meta(cls, path: Path, access: str) -> dict | None:
        """What a case needs: as Zarr's, or for `translate` as `geotiff-large`'s.

        Args:
            path: The fixture.
            access: The access pattern.

        Returns:
            As `Zarr.meta`, or `GeoTiffLarge.meta`.
        """
        return GeoTiffLarge.meta(path, access) if access == "translate" else super().meta(path, access)

    @classmethod
    def reader(cls, tool: str, access: str, meta: dict):
        """How a tool reads a fixture: as Zarr's, or for `translate` as `geotiff-large`'s.

        Args:
            tool: `terrio` or `gdal`.
            access: The access pattern.
            meta: What `meta` returned for the fixture.

        Returns:
            As `Zarr.reader`, or `GeoTiffLarge.reader`.
        """
        return GeoTiffLarge.reader(tool, access, meta) if access == "translate" else super().reader(tool, access, meta)


FORMATS["zarr-large"] = ZarrLarge


class GeoParquetLarge(GeoParquet):
    """A GeoParquet file larger than a capped worker's memory (`run --memory-max`): reads of
    bounded outputs (bboxes, threads, an attribute filter), as GeoParquet's, without every row.

    A GeoParquet fixture's rows tiled k x k over k x k of its extents, each copy's geometries
    translated by GDAL's SQLite dialect (`ST_Translate`, SpatiaLite; reference: GDAL 3.13.3) and
    written by GDAL with that fixture's options, without sorting again: each copy keeps the
    fixture's order (sorted by bbox), the copies in rows of tiles. The reads return about as many
    rows as from the source fixture: bboxes of GeoParquet's size (1/(10 K) of the extent's side),
    spread over the copies, and a `where` of `id < 4000 // K²` over the copies' `id`s, which every
    row group holds.
    """

    # name: (the GeoParquet fixture whose rows are tiled, tiles per side)
    FIXTURES = {"poly_wkb_rg64k_zstd_bbox_sorted_6x6": ("poly_wkb_rg64k_zstd_bbox_sorted", 6)}
    ACCESS = ["bbox", "bbox16", "threads4", "where"]
    K = 6  # tiles per side of every fixture: `EXTENT`, `BOX` and `WHERE` are theirs
    EXTENT = (GeoParquet.EXTENT[0], GeoParquet.EXTENT[1], GeoParquet.EXTENT[0] + K * (GeoParquet.EXTENT[2] - GeoParquet.EXTENT[0]),
              GeoParquet.EXTENT[1] + K * (GeoParquet.EXTENT[3] - GeoParquet.EXTENT[1]))
    BOX = GeoParquet.BOX * K
    WHERE_BELOW = GeoParquet.WHERE_BELOW // K**2  # 111 of each copy's ids: 3,996 rows
    WHERE = f"{GeoParquet.WHERE_COLUMN} < {WHERE_BELOW}"

    @classmethod
    def axes(cls, name: str) -> dict:
        """The values of the matrix's axes for a fixture.

        Args:
            name: The fixture's name.

        Returns:
            Its `codec`, `dtype` and `layout`.
        """
        src, k = cls.FIXTURES[name]
        axes = GeoParquet.axes(src)
        return {**axes, "layout": f"{axes['layout']}/{k}x{k} tiles"}

    @classmethod
    def make(cls, out: Path) -> None:
        """Writes the fixtures that are not there yet, through a VRT of translated copies of their
        source fixture, and the warm-up file.

        Args:
            out: The directory of the format's fixtures.
        """
        from xml.sax.saxutils import escape

        from osgeo import gdal

        gdal.UseExceptions()
        sources = GeoParquet.sources(out)
        x0, y0, x1, y1 = GeoParquet.EXTENT
        for name, (src, k) in cls.FIXTURES.items():
            path = out / f"{name}.parquet"
            if path.exists():
                continue
            if k != cls.K:
                raise ValueError(f"{name}: {k} tiles per side, where EXTENT covers {cls.K}")
            geom, rows, rg, comp, enc, cover, sort = GeoParquet.FIXTURES[src]
            lco = [f"ROW_GROUP_SIZE={rg}", f"COMPRESSION={comp}", f"GEOMETRY_ENCODING={enc}", f"WRITE_COVERING_BBOX={'YES' if cover else 'NO'}"]
            with tempfile.TemporaryDirectory(dir=out) as work:  # the source fixture once, gone once the file is written
                tile = Path(work) / "tile.parquet"
                gdal.VectorTranslate(str(tile), str(sources[geom]), format="Parquet",
                                     layerCreationOptions=[*lco, f"SORT_BY_BBOX={'YES' if sort else 'NO'}"], limit=rows)
                layers = "".join(
                    f'<OGRVRTLayer name="t{j}_{i}"><SrcDataSource>{escape(str(tile))}</SrcDataSource>'
                    f'<SrcSQL dialect="SQLite">SELECT ST_Translate(geometry, {i * (x1 - x0)}, {j * (y1 - y0)}, 0) AS geometry, id, value, class, year FROM tile</SrcSQL>'
                    f'<LayerSRS>EPSG:32631</LayerSRS></OGRVRTLayer>'
                    for j in range(k) for i in range(k))
                kind = {"polygon": "wkbPolygon", "point": "wkbPoint", "line": "wkbLineString"}[geom]
                vrt = (f'<OGRVRTDataSource><OGRVRTUnionLayer name="{name}">{layers}<GeometryType>{kind}</GeometryType>'
                       '<LayerSRS>EPSG:32631</LayerSRS></OGRVRTUnionLayer></OGRVRTDataSource>')
                publish(path, lambda tmp, vrt=vrt, lco=lco: gdal.VectorTranslate(str(tmp), vrt, format="Parquet", layerCreationOptions=[*lco, "SORT_BY_BBOX=NO"]))
            print(f"{path.name}: {path.stat().st_size >> 20} MB", flush=True)
        publish(out / "_warmup.parquet", lambda tmp: gdal.VectorTranslate(str(tmp), str(sources["point"]), format="Parquet", limit=100))


FORMATS["geoparquet-large"] = GeoParquetLarge


# =============================================================================================
# GRIB


class Grib(GeoTiff):
    """GRIB2 fixtures (by data representation and message count), read as the GeoTIFF fixtures are.

    GDAL's GRIB driver (GDAL 3.13.3) writes `terrain` data (float32, 2048 x 2048) on a
    regular latitude/longitude grid (EPSG:4326, 0.05 degrees), one message per band, with its
    default product (a parameter of category 255, without units, so no unit conversion applies),
    packed at the bit width GDAL picks (11 to 16 bits; IEEE keeps float32). Both tools read the
    values as float64. GRIB has no tiles: both tools decode a window's band whole.
    """

    # name: (bands, GDAL's creation options, data representation template and the bits a value
    # is stored in, as GDAL 3.13.3 writes the fixtures)
    FIXTURES = {
        "simple": (3, ["DATA_ENCODING=SIMPLE_PACKING"], "5.0 simple 12-bit"),
        "complex": (3, ["DATA_ENCODING=COMPLEX_PACKING"], "5.2 complex 12-bit"),
        "complex_sd2": (3, ["DATA_ENCODING=COMPLEX_PACKING", "SPATIAL_DIFFERENCING_ORDER=2"], "5.3 complex+sd2 11-bit"),
        "ieee": (3, ["DATA_ENCODING=IEEE_FLOATING_POINT"], "5.4 IEEE float32"),
        "png": (3, ["DATA_ENCODING=PNG"], "5.41 PNG 16-bit"),
        "jpeg2000": (3, ["DATA_ENCODING=JPEG2000"], "5.40 JPEG 2000 12-bit"),
        "simple_12b": (12, ["DATA_ENCODING=SIMPLE_PACKING"], "5.0 simple 12-bit"),
    }
    # As GeoTIFF's, with `band` (one message) in place of an overview: GRIB has none.
    ACCESS = ["window", "windows16", "full", "band", "threads4"]
    EXT = ".grib2"
    SIZE = 2048
    BAND = 2  # the band `band` reads, as a band number (from 1)

    @classmethod
    def axes(cls, name: str) -> dict:
        """The values of the matrix's axes for a fixture.

        Args:
            name: The fixture's name.

        Returns:
            Its `codec`, `dtype` and `layout`.
        """
        bands, _, codec = cls.FIXTURES[name]
        return {"codec": codec, "dtype": "float64", "layout": f"{bands} messages"}  # the type both tools read

    @classmethod
    def make(cls, out: Path) -> None:
        """Writes the format's fixtures that are not there yet, and its warm-up file.

        The warm-up file holds one small message in each of the fixtures' data representations,
        so that its read loads every decoder (GDAL's JPEG 2000 plugin among them) before a timed
        read.

        Args:
            out: The directory of the format's fixtures.
        """
        import numpy as np
        from osgeo import gdal

        gdal.UseExceptions()

        def image(size, bands):
            mem = gdal.GetDriverByName("MEM").Create("", size, size, bands, gdal.GDT_Float32)
            mem.SetGeoTransform((-0.025 * size, 0.05, 0, 0.025 * size, 0, -0.05))
            mem.SetProjection("EPSG:4326")
            for b, v in enumerate(terrain(np, size, bands, "float32")):
                mem.GetRasterBand(b + 1).WriteArray(v)
            return mem

        def warmup(tmp):
            warm, parts = image(256, 1), []
            for opts in dict.fromkeys(tuple(opts) for _, opts, _ in cls.FIXTURES.values()):
                part = tmp.with_name(f"part{len(parts)}{cls.EXT}")
                gdal.Translate(str(part), warm, format="GRIB", creationOptions=list(opts))
                parts.append(part.read_bytes())
            tmp.write_bytes(b"".join(parts))  # GRIB messages concatenate

        publish(out / f"_warmup{cls.EXT}", warmup)
        for name, (bands, opts, _) in cls.FIXTURES.items():
            path = out / f"{name}{cls.EXT}"
            if path.exists():
                continue
            src = image(cls.SIZE, bands)
            publish(path, lambda tmp: gdal.Translate(str(tmp), src, format="GRIB", creationOptions=opts))
            print(f"{path.name}: {path.stat().st_size >> 20} MB", flush=True)

    @staticmethod
    def messages(path: Path) -> list[int]:
        """The lengths of a GRIB2 file's messages, from each one's indicator section (section 0).

        Args:
            path: The file.

        Returns:
            Each message's total length, in bytes, in file order.

        Raises:
            ValueError: The file holds something other than GRIB2 messages, or a message's length
                is shorter than its indicator section or runs past the end of the file.
        """
        out, size = [], path.stat().st_size
        with open(path, "rb") as f:
            while head := f.read(16):
                start = f.tell() - len(head)
                if len(head) < 16 or head[:4] != b"GRIB" or head[7] != 2:
                    raise ValueError(f"{path}: not a GRIB2 message at byte {start}")
                (n,) = struct.unpack(">Q", head[8:])
                if n < 16 or start + n > size:
                    raise ValueError(f"{path}: the GRIB2 message at byte {start} has a length of {n} bytes")
                out.append(n)
                f.seek(start + n)
        return out

    @classmethod
    def meta(cls, path: Path, access: str) -> dict | None:
        """What a read of a fixture needs: the messages of the bands it reads, whole.

        Every message holds one band (GDAL writes one field a message), and a message has no
        tiles, so a window of a band counts its whole message: exact for complex, PNG and JPEG 2000
        packing, an upper bound for simple and IEEE packing, whose fixed-width values a reader
        could read for the window's rows only. `band` counts its message only: a reader also
        reads the other messages' headers to list the bands.

        Args:
            path: The fixture.
            access: The access pattern.

        Returns:
            `size`, `xsize`, `ysize` and `need_bytes`, or `None` for an access GRIB does not
            have (such as `overview`).
        """
        if access not in cls.ACCESS:
            return None
        lengths = cls.messages(path)
        need = lengths[cls.BAND - 1] if access == "band" else sum(lengths)
        return {"size": cls.SIZE, "xsize": cls.SIZE, "ysize": cls.SIZE, "need_bytes": need}

    @classmethod
    def reader(cls, tool: str, access: str, meta: dict):
        """How a tool reads a fixture in an access pattern: GeoTIFF's reads, and one band.

        Args:
            tool: `terrio` or `gdal`.
            access: The access pattern.
            meta: What `meta` returned for the fixture.

        Returns:
            `(open, items, check, warm)`, as `GeoTiff.reader`'s.
        """
        open_, items, check, warm = GeoTiff.reader(tool, "full" if access == "band" else access, meta)
        if access == "band":
            items = [(lambda ds: ds.read(cls.BAND)) if tool == "terrio" else (lambda ds: ds.GetRasterBand(cls.BAND).ReadAsArray())]
        return open_, items, check, warm


FORMATS["grib"] = Grib
PATHS["grib"] = [
    "crates/terrio/src/drivers/grib.rs",
    "crates/terrio/src/drivers/grib/*",
    "crates/terrio/src/drivers/jp2.rs",  # JPEG 2000 messages
    "crates/terrio/src/drivers/jp2/*",  # `tile_index`: the codestream's tile reads
    "crates/terrio/src/cog.rs",  # `WindowSource`: the lazy window and band reads
    "crates/terrio/src/geotiff.rs",  # `FileCursor`, the local file's positioned reads
    "crates/terrio/src/formats.rs",  # `remote_is_grib`: a URL's driver
    "crates/terrio/src/drivers/mod.rs",  # `open_lazy`'s dispatch
    "crates/terrio/src/drivers/common.rs",
    "python/python/terrio/rio/*",
    "python/src/pixel.rs",
    "python/src/raster.rs",
]


# =============================================================================================
# netCDF and HDF5


class NetCdf(GeoTiff):
    """netCDF fixtures (classic and netCDF-4, by compression, chunking and type) and reads of one variable.

    GDAL's netCDF driver (GDAL 3.13.3) writes each fixture with its multidimensional API: a 2-D
    variable `a` (y, x), then the variable read, `b` (time, y, x), of three time steps of the
    GeoTIFF fixtures' `terrain` data in EPSG:32631 with a `_FillValue`. GDAL's raster API would
    write one variable per band instead, each a subdataset. The y coordinate increases, as in GDAL's
    own netCDF writes and most CF files, so both tools turn the grid north-up. Both read `b` by its
    subdataset name (`NETCDF:"file.nc":b`), as a variable of a file with several is read, its time
    steps as bands: a reader that decodes every variable pays for `a` too. netCDF-4 DEFLATE has
    GDAL's shuffle filter.
    """

    # name: (file format, dtype, chunk (time, y, x) or None for contiguous, compress)
    FIXTURES = {
        "nc3_f32": ("NC", "float32", None, "NONE"),
        "nc4_f32": ("NC4", "float32", None, "NONE"),
        "nc4_f32_deflate_c512": ("NC4", "float32", (1, 512, 512), "DEFLATE"),
        "nc4_f32_deflate_c256": ("NC4", "float32", (1, 256, 256), "DEFLATE"),
        "nc4_f32_deflate_rows": ("NC4", "float32", (1, 1, 2048), "DEFLATE"),
        "nc4_f32_deflate_t3": ("NC4", "float32", (3, 512, 512), "DEFLATE"),
        "nc4_i16_deflate_c512": ("NC4", "int16", (1, 512, 512), "DEFLATE"),
    }
    # As GeoTIFF's, with `band` (one time step) in place of an overview: netCDF has none.
    ACCESS = ["window", "windows16", "full", "band", "threads4"]
    EXT = ".nc"
    SIZE, STEPS = 2048, 3
    FLIPS = True  # the readers turn the file's south-up rows north-up
    BAND = 2  # the time step `band` reads, as a band number (from 1)

    @staticmethod
    def subdataset(path: str) -> str:
        """The name of a fixture's variable `b`, as GDAL and terrio open it.

        Args:
            path: The fixture's path or URL (`/vsicurl/` or `/vsis3/` prefixed for GDAL).

        Returns:
            Its subdataset name.
        """
        return f'NETCDF:"{path}":b'

    @classmethod
    def axes(cls, name: str) -> dict:
        """The values of the matrix's axes for a fixture.

        Args:
            name: The fixture's name.

        Returns:
            Its `codec`, `dtype` and `layout`.
        """
        fmt, dtype, chunk, compress = cls.FIXTURES[name]
        codec = compress.lower() + ("+shuffle" if compress == "DEFLATE" else "")
        return {
            "codec": codec if cls.EXT == ".h5" else f"{fmt}/{codec}",  # an HDF5 file has no netCDF format
            "dtype": dtype,
            "layout": ("chunk " + "x".join(map(str, chunk)) if chunk else "contiguous") + f"/{cls.STEPS} steps",
        }

    @staticmethod
    def write(path: Path, fmt: str, data, chunk: tuple[int, int, int] | None, compress: str) -> None:
        """Writes a fixture: the variables `a` and `b` on a south-up grid.

        Args:
            path: The file to write.
            fmt: GDAL's netCDF `FORMAT`: `NC` (classic) or `NC4`.
            data: `b`'s values, `(time, y, x)`, north-up; `a` is minus its first step.
            chunk: `b`'s chunk shape, or `None` for contiguous storage.
            compress: `NONE` or `DEFLATE`.
        """
        import numpy as np
        from osgeo import gdal, osr

        gdal.UseExceptions()
        steps, size, _ = data.shape
        srs = osr.SpatialReference()
        srs.ImportFromEPSG(32631)
        ds = gdal.GetDriverByName("netCDF").CreateMultiDimensional(str(path), [], [f"FORMAT={fmt}"])
        root = ds.GetRootGroup()
        time_, y, x = (root.CreateDimension("time", None, None, steps),
                       root.CreateDimension("y", gdal.DIM_TYPE_HORIZONTAL_Y, None, size),
                       root.CreateDimension("x", gdal.DIM_TYPE_HORIZONTAL_X, None, size))
        f64 = gdal.ExtendedDataType.Create(gdal.GDT_Float64)
        # Cell centres of the GeoTIFF fixtures' grid (500000, 5000000 top left, 10 m), y increasing.
        for dim, values in ((time_, np.arange(steps, dtype="float64")),
                            (y, 5000000 - 10 * size + 5 + 10 * np.arange(size, dtype="float64")),
                            (x, 500005 + 10 * np.arange(size, dtype="float64"))):
            root.CreateMDArray(dim.GetName(), [dim], f64).Write(values)
        kind = gdal.ExtendedDataType.Create(gdal.GDT_Float32 if data.dtype == "float32" else gdal.GDT_Int16)
        opts = [] if chunk is None else ["BLOCKSIZE=" + ",".join(map(str, chunk))]
        opts += ["COMPRESS=DEFLATE", "ZLEVEL=4"] if compress == "DEFLATE" else []
        nodata = -9999 if data.dtype == "float32" else -32768
        for name, dims, values in (("a", [y, x], -data[0][::-1]), ("b", [time_, y, x], data[:, ::-1])):
            arr = root.CreateMDArray(name, dims, kind, opts if name == "b" else [])
            arr.SetNoDataValueDouble(nodata)
            arr.SetSpatialRef(srs)
            arr.Write(np.ascontiguousarray(values))

    @classmethod
    def make(cls, out: Path) -> None:
        """Writes the format's fixtures that are not there yet, and its warm-up file.

        Args:
            out: The directory of the format's fixtures.
        """
        import numpy as np

        warm = terrain(np, 256, 1, "float32")
        publish(out / f"_warmup{cls.EXT}", lambda tmp: cls.write(tmp, "NC4", warm, (1, 256, 256), "DEFLATE"))
        for name, (fmt, dtype, chunk, compress) in cls.FIXTURES.items():
            path = out / f"{name}{cls.EXT}"
            if path.exists():
                continue
            data = terrain(np, cls.SIZE, cls.STEPS, dtype)
            publish(path, lambda tmp: cls.write(tmp, fmt, data, chunk, compress))
            print(f"{path.name}: {path.stat().st_size >> 20} MB", flush=True)

    @classmethod
    def meta(cls, path: Path, access: str) -> dict | None:
        """What a read of a fixture needs: the bytes of `b`'s chunks it touches, or its values.

        A chunked variable's chunks are located by GDAL (`GetRawBlockInfo`) and each counted
        once. A contiguous one is read at any granularity: its `need_bytes` is the values the read
        covers, which a reader of whole rows exceeds. `a` is never needed.

        Args:
            path: The fixture.
            access: The access pattern.

        Returns:
            `size`, `xsize`, `ysize` and `need_bytes`, or `None` for an access netCDF does not
            have (such as `overview`).
        """
        if access not in cls.ACCESS:
            return None
        import numpy as np
        from osgeo import gdal

        gdal.UseExceptions()
        arr = gdal.OpenEx(str(path), gdal.OF_MULTIDIM_RASTER).GetRootGroup().OpenMDArray("b")
        steps, size, _ = (d.GetSize() for d in arr.GetDimensions())
        wins = {"window": windows(size, 1), "windows16": windows(size, 16), "threads4": windows(size, 16)}.get(access, [(0, 0, size, size)])
        bands = [cls.BAND - 1] if access == "band" else range(steps)
        ct, ch, cw = arr.GetBlockSize()
        if not ch:  # contiguous
            covered = np.zeros((size, size), bool)
            for x, y, w, h in wins:
                covered[y : y + h, x : x + w] = True
            need = int(covered.sum()) * len(bands) * arr.GetDataType().GetSize()
        else:
            # Flipped, the raster's rows [y, y + h) are the file's [size - y - h, size - y).
            rows = [(size - y - h, size - y) if cls.FLIPS else (y, y + h) for _, y, _, h in wins]
            chunks = {
                (b // ct, cy, cx)
                for b in bands
                for (x, _, w, _), (r0, r1) in zip(wins, rows)
                for cy in range(r0 // ch, (r1 - 1) // ch + 1)
                for cx in range(x // cw, (x + w - 1) // cw + 1)
            }
            need = sum(arr.GetRawBlockInfo(list(c)).GetSize() for c in chunks)
        return {"size": size, "xsize": size, "ysize": size, "need_bytes": need}

    @classmethod
    def reader(cls, tool: str, access: str, meta: dict):
        """How a tool reads a fixture in an access pattern: GeoTIFF's reads of variable `b`.

        Args:
            tool: `terrio` or `gdal`.
            access: The access pattern.
            meta: What `meta` returned for the fixture.

        Returns:
            `(open, items, check, warm)`, as `GeoTiff.reader`'s.
        """
        _, items, check, (_, warm_read) = GeoTiff.reader(tool, "full" if access == "band" else access, meta)
        if tool == "terrio":
            import terrio.rio as rio

            def open_(p):
                return rio.open(cls.subdataset(p))

            def band(ds):
                return ds.read(cls.BAND)
        else:
            from osgeo import gdal

            gdal.UseExceptions()

            def open_(p):
                return gdal.Open(cls.subdataset(_vsi(p)))

            def band(ds):
                return ds.GetRasterBand(cls.BAND).ReadAsArray()

        return open_, [band] if access == "band" else items, check, (open_, warm_read)


class Hdf5(NetCdf):
    """netCDF-4 fixtures named `.h5`, read with GDAL's HDF5 driver and terrio's (`HDF5:"file.h5"://b`).

    The files are those `NetCdf` writes; under an HDF5 name, GDAL and terrio read them as HDF5
    datasets, without the netCDF conventions: neither finds the CRS or the geotransform, and both
    read the rows as stored, south-up.
    """

    FIXTURES = {name: NetCdf.FIXTURES[name] for name in ("nc4_f32", "nc4_f32_deflate_c512", "nc4_f32_deflate_t3")}
    EXT = ".h5"
    FLIPS = False

    @staticmethod
    def subdataset(path: str) -> str:
        """The name of a fixture's dataset `b`, as GDAL and terrio open it.

        Args:
            path: The fixture's path or URL (`/vsicurl/` or `/vsis3/` prefixed for GDAL).

        Returns:
            Its subdataset name.
        """
        return f'HDF5:"{path}"://b'


FORMATS["netcdf"], FORMATS["hdf5"] = NetCdf, Hdf5
PATHS["netcdf"] = [
    "crates/terrio/src/drivers/netcdf.rs",
    "crates/terrio/src/drivers/hdf5.rs",  # a netCDF-4 file's HDF5 structure
    "crates/terrio/src/drivers/cf.rs",  # the CRS of a CF grid mapping
    "crates/terrio/src/drivers/mod.rs",  # `open_subdataset`
    "crates/terrio/src/dataset.rs",  # a subdataset name's open
    "crates/terrio/src/formats.rs",  # the driver found by name and content
    "crates/terrio/src/drivers/common.rs",
    "crates/terrio/src/drivers/nodata.rs",  # `apply_pam`: every read looks for a sidecar, though none is written
    "crates/terrio/src/declared.rs",  # the variable's declared size, checked before its values are read
    "python/python/terrio/rio/*",
    "python/src/pixel.rs",
    "python/src/raster.rs",
]
# A 3-D HDF5 dataset has no georeferencing: `cf.rs` is not read.
PATHS["hdf5"] = [p for p in PATHS["netcdf"] if not p.endswith(("/netcdf.rs", "/cf.rs"))] + ["crates/terrio/src/drivers/hdfeos.rs"]




# =============================================================================================
# JPEG 2000


class Jpeg2000(GeoTiff):
    """JPEG 2000 fixtures (by wavelet, quality, tile size and bands), read as the GeoTIFF fixtures are.

    GDAL's JP2OpenJPEG driver (GDAL 3.13.3, OpenJPEG) writes the GeoTIFF fixtures' `terrain` data
    as `.jp2` files with a GeoJP2 box: reversible 5/3 at `QUALITY=100` (lossless) or irreversible
    9/7 at `QUALITY=25` (a quarter of the raw size), in tiles of 512, 1024 or 4096 (one tile)
    pixels, with six resolution levels (the 8x decimated read decodes the fourth, counting from
    full resolution), three (it decodes the 4x level and decimates it) or one (it decodes full
    resolution). Three bands are coded with the multiple component transform (GDAL's `YCC=YES`,
    its default for RGB).
    """

    # name: (dtype, bands, size, tile, reversible, resolution levels)
    FIXTURES = {
        "u16_rev_t1024": ("uint16", 1, 4096, 1024, True, 6),
        "u16_rev_r3_t1024": ("uint16", 1, 4096, 1024, True, 3),
        "u16_rev_r1_t1024": ("uint16", 1, 4096, 1024, True, 1),
        "u16_rev_t512": ("uint16", 1, 4096, 512, True, 6),
        "u16_rev_single": ("uint16", 1, 4096, 4096, True, 6),
        "u16_lossy_t1024": ("uint16", 1, 4096, 1024, False, 6),
        "u8_rgb_rev_t1024": ("uint8", 3, 4096, 1024, True, 6),
        "u8_rgb_lossy_t1024": ("uint8", 3, 4096, 1024, False, 6),
    }
    EXT = ".jp2"

    @staticmethod
    def axes(name: str) -> dict:
        """The values of the matrix's axes for a fixture.

        Args:
            name: The fixture's name.

        Returns:
            Its `codec`, `dtype` and `layout`.
        """
        dtype, bands, size, tile, reversible, resolutions = Jpeg2000.FIXTURES[name]
        grid = f"tile {tile}" if tile < size else "one tile"
        return {
            "codec": "5/3 lossless" if reversible else "9/7 q25",
            "dtype": dtype,
            "layout": f"{grid}/{resolutions} res/{bands}b",
        }

    @staticmethod
    def options(tile: int, reversible: bool, resolutions: int = 6) -> list[str]:
        """GDAL's JP2OpenJPEG creation options of a fixture.

        Args:
            tile: The tile side, in pixels.
            reversible: Lossless 5/3, or 9/7 at a quarter of the raw size.
            resolutions: The number of resolution levels, full resolution included.

        Returns:
            The creation options.
        """
        quality = ["REVERSIBLE=YES", "QUALITY=100"] if reversible else ["QUALITY=25"]
        return [*quality, f"BLOCKXSIZE={tile}", f"BLOCKYSIZE={tile}", f"RESOLUTIONS={resolutions}"]

    @staticmethod
    def make(out: Path) -> None:
        """Writes the format's fixtures that are not there yet, and its warm-up file.

        Args:
            out: The directory of the format's fixtures.
        """
        import numpy as np
        from osgeo import gdal

        gdal.UseExceptions()
        warm = gdal.GetDriverByName("MEM").Create("", 256, 256, 1)
        warm.SetGeoTransform((0, 1, 0, 0, 0, -1))
        publish(out / "_warmup.jp2", lambda tmp: gdal.Translate(str(tmp), warm, format="JP2OpenJPEG", creationOptions=["REVERSIBLE=YES", "QUALITY=100"]))
        types = {"uint8": "Byte", "uint16": "UInt16"}
        for name, (dtype, bands, size, tile, reversible, resolutions) in Jpeg2000.FIXTURES.items():
            path = out / f"{name}.jp2"
            if path.exists():
                continue
            mem = gdal.GetDriverByName("MEM").Create("", size, size, bands, gdal.GetDataTypeByName(types[dtype]))
            mem.SetGeoTransform((500000, 10, 0, 5000000, 0, -10))
            mem.SetProjection("EPSG:32631")
            for b, v in enumerate(terrain(np, size, bands, dtype)):
                mem.GetRasterBand(b + 1).WriteArray(v)
            opts = Jpeg2000.options(tile, reversible, resolutions)
            publish(path, lambda tmp: gdal.Translate(str(tmp), mem, format="JP2OpenJPEG", creationOptions=opts))
            print(f"{path.name}: {path.stat().st_size >> 20} MB", flush=True)

    @staticmethod
    def tiles(path: Path) -> tuple[tuple[int, ...], dict[int, int]]:
        """A JPEG 2000 file's tile grid and each tile's bytes, from its codestream's markers.

        Args:
            path: A `.jp2` file (its `jp2c` box holds the codestream) or a bare codestream.

        Returns:
            `((Xsiz, Ysiz, XOsiz, YOsiz, XTsiz, YTsiz, XTOsiz, YTOsiz), {tile index: bytes})`: the
            SIZ marker's image and tile grid, and the summed length (`Psot`) of each tile's
            tile-parts, their SOT marker segments included.

        Raises:
            ValueError: The file holds no codestream, or one not starting with SOC and SIZ.
        """
        b = path.read_bytes()
        cs, end = 0, len(b)  # the codestream's start and end
        if not b.startswith(b"\xff\x4f"):  # JP2 boxes: find the codestream's
            while True:
                if cs + 8 > len(b):
                    raise ValueError(f"{path}: no codestream")
                n, kind = struct.unpack_from(">I4s", b, cs)
                head = 8
                if n == 1:  # a 64-bit box length follows the type
                    n, head = struct.unpack_from(">Q", b, cs + 8)[0], 16
                if kind == b"jp2c":
                    end = cs + n if n else len(b)  # boxes may follow it
                    cs += head
                    break
                if n < head:  # 0 (the box runs to the end of the file) or malformed: no codestream after it
                    raise ValueError(f"{path}: no codestream")
                cs += n
        if b[cs : cs + 4] != b"\xff\x4f\xff\x51":
            raise ValueError(f"{path}: the codestream does not start with SOC and SIZ")
        grid = struct.unpack_from(">8I", b, cs + 8)
        parts: dict[int, int] = {}
        pos = cs + 2
        while pos + 4 <= end:
            marker, length = struct.unpack_from(">2H", b, pos)
            if marker == 0xFFD9:  # EOC
                break
            if marker == 0xFF90:  # SOT: Lsot, Isot, Psot (0: the last tile-part, up to EOC), TPsot, TNsot
                isot, psot = struct.unpack_from(">HI", b, pos + 4)
                psot = psot or end - 2 - pos
                parts[isot] = parts.get(isot, 0) + psot
                pos += psot
            else:
                pos += 2 + length
        return grid, parts

    @staticmethod
    def meta(path: Path, access: str) -> dict:
        """What a read of a fixture needs, from the codestream's tile-parts.

        A read needs the tile-parts of the tiles it touches, each once. The decimated read
        (`overview`) of a file with lower resolution levels decodes only those of every tile,
        which the file does not locate (it has no TLM or PLT markers), so its `need_bytes` is every
        tile's: an upper bound. A window's is an upper bound too, at tile-part granularity: it
        needs only the precincts it covers (GDAL's default precincts are 512 x 512 at full
        resolution).

        Args:
            path: The fixture.
            access: The access pattern.

        Returns:
            `size`, `xsize`, `ysize` and `need_bytes`, as `GeoTiff.meta`.
        """
        (xsiz, ysiz, xo, yo, xt, yt, xto, yto), parts = Jpeg2000.tiles(path)
        xsize, ysize = xsiz - xo, ysiz - yo
        size = min(xsize, ysize)
        across = -(-(xsiz - xto) // xt)
        wins = {"window": windows(size, 1), "windows16": windows(size, 16), "threads4": windows(size, 16)}.get(access, [(0, 0, xsize, ysize)])
        touched = {
            ty * across + tx
            for x, y, w, h in wins
            for ty in range((yo + y - yto) // yt, (yo + y + h - 1 - yto) // yt + 1)
            for tx in range((xo + x - xto) // xt, (xo + x + w - 1 - xto) // xt + 1)
        }
        return {"size": size, "xsize": xsize, "ysize": ysize, "need_bytes": sum(parts.get(t, 0) for t in touched)}


FORMATS["jpeg2000"] = Jpeg2000
PATHS["jpeg2000"] = [
    "crates/terrio/src/drivers/jp2.rs",
    "crates/terrio/src/drivers/jp2/*",  # `tile_index`: the codestream's tile reads
    "crates/terrio/src/drivers/gdal_overview.rs",  # the decimated read's resampling
    "crates/terrio/src/cog.rs",  # the lazy window reads `Jp2Window` serves
    "crates/terrio/src/drivers/mod.rs",  # `open_lazy`'s dispatch
    "crates/terrio/src/declared.rs",  # the header's checks
    "crates/terrio/src/drivers/nodata.rs",  # PAM sidecars
    "crates/terrio/src/geotiff.rs",  # GeoJP2's GeoTIFF tags
    "crates/terrio/src/resampled_read.rs",
    "python/python/terrio/rio/*",
    "python/src/pixel.rs",
    "python/src/raster.rs",
]




# =============================================================================================
# HTTP server with a simulated round-trip time, logging every request.

_lock = threading.Condition()
_log: list[tuple[float, float, int, str]] = []  # (start, end, bytes, path)
_busy = 0  # requests being served: the runner reads the log once none is


def _settled_log() -> list[tuple[float, float, int, str]]:
    """Wait until every received request has been recorded.

    Returns:
        The completed request log.

    Raises:
        TimeoutError: If handlers remain active after the accounting timeout.
    """
    with _lock:
        # On a limited link, a killed worker's connections may still hold reservations: wait
        # while the link has any, then 10 s more.
        while not _lock.wait_for(lambda: _busy == 0, timeout=max(0.0, _link_free - time.perf_counter()) + 10):
            if _link_free + 10 <= time.perf_counter():
                raise TimeoutError("HTTP handlers did not finish accounting")
        return list(_log)


# `--source s3` reads `s3://BUCKET/<file>` through each tool's S3 client, signed with dummy keys,
# from the same server: path-style requests for `/BUCKET/<file>` answer `<file>`.
BUCKET = "perf-matrix"
# `--source s3` of the write formats sends the outputs to a second bucket: the run's writes directory
# (`_Handler.write_root`), where an object is the file it is stored as, so that the comparison with
# GDAL's reference reads it as it reads a local write. PUT, the multipart POSTs and DELETE answer here.
WRITE_BUCKET = "perf-matrix-out"
# Plain HTTP, path-style, dummy keys: never the user's credentials. `run` gives it to S3 samples
# only, with the server as the endpoint, and drops the user's other AWS settings there, which could
# add a session token or a profile; local and HTTP samples keep the user's environment.
S3_ENV = {"AWS_HTTPS": "NO", "AWS_VIRTUAL_HOSTING": "FALSE", "AWS_REGION": "us-east-1",
          "AWS_ACCESS_KEY_ID": "perf-matrix", "AWS_SECRET_ACCESS_KEY": "perf-matrix",
          # no configuration or credentials file of the user's, wherever it is
          "AWS_CONFIG_FILE": os.devnull, "AWS_SHARED_CREDENTIALS_FILE": os.devnull, "CPL_AWS_CREDENTIALS_FILE": os.devnull,
          # nor a GDAL configuration file of the user's that could set AWS options
          "GDAL_CONFIG_FILE": os.devnull}
_AWS_USER = ("AWS_SESSION_TOKEN", "AWS_PROFILE", "AWS_DEFAULT_PROFILE", "AWS_NO_SIGN_REQUEST", "AWS_DEFAULT_REGION",
             "AWS_ROLE_ARN", "AWS_WEB_IDENTITY_TOKEN_FILE", "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
             "AWS_CONTAINER_CREDENTIALS_FULL_URI", "AWS_REQUEST_PAYER")


def _vsi(p: str) -> str:
    """GDAL's path for a fixture: a local path as it is, else through `/vsis3/` or `/vsicurl/`.

    Args:
        p: A local path, an `s3://` URL or an HTTP URL.

    Returns:
        The path GDAL opens.
    """
    if p.startswith("/"):
        return p
    return "/vsis3/" + p.removeprefix("s3://") if p.startswith("s3://") else "/vsicurl/" + p


# `--source s3-public` reads a format's objects in public buckets (`S3_PUBLIC`) from AWS S3 itself,
# over HTTPS, through each tool's S3 client, unsigned: no credentials, none of the user's AWS
# settings. The harness's server sees none of these requests: each tool counts its own.
S3_PUBLIC_REGION = "us-west-2"
S3_PUBLIC_ENV = {"AWS_NO_SIGN_REQUEST": "YES", "AWS_REGION": S3_PUBLIC_REGION,
                 "AWS_CONFIG_FILE": os.devnull, "AWS_SHARED_CREDENTIALS_FILE": os.devnull, "CPL_AWS_CREDENTIALS_FILE": os.devnull,
                 "GDAL_CONFIG_FILE": os.devnull, "AWS_EC2_METADATA_DISABLED": "true",
                 "CPL_VSIL_NETWORK_STATS_ENABLED": "YES"}  # GDAL's request and byte counters, which `network_counts` reads


def s3_public_env(env: dict) -> dict:
    """A public S3 sample's environment: unsigned, without any `AWS_` setting of the user's.

    Args:
        env: The worker environment.

    Returns:
        The environment without any `AWS_` variable (keys, session token, profile, endpoint), plus
        `S3_PUBLIC_ENV`.
    """
    return {k: v for k, v in env.items() if not k.startswith("AWS_")} | S3_PUBLIC_ENV


@functools.cache
def check_public(url: str, size: int, etag: str) -> None:
    """Checks, with an unsigned HEAD, that a public object is still the pinned one, once a run.

    The ETag changes whenever the object is written again; the SHA-256 is pinned on its download.

    Args:
        url: The object's `s3://` URL.
        size: Its pinned size in bytes.
        etag: Its pinned ETag, quoted as S3 sends it.

    Raises:
        ValueError: If its size or ETag is not the pinned one.
        OSError: If it cannot be reached.
    """
    import urllib.request

    bucket, key = url.removeprefix("s3://").split("/", 1)
    # path-style: a bucket name with dots matches no virtual-hosted certificate
    request = urllib.request.Request(f"https://s3.{S3_PUBLIC_REGION}.amazonaws.com/{bucket}/{urllib.parse.quote(key)}", method="HEAD")
    with urllib.request.urlopen(request, timeout=60) as answer:
        got = (int(answer.headers["Content-Length"]), answer.headers["ETag"])
    if got != (size, etag):
        raise ValueError(f"{url}: {got[0]} bytes with ETag {got[1]}, not the pinned {size} bytes with {etag}")


def network_counts(tool: str) -> dict:
    """The requests and received bytes of this process so far, by the tool's own counters.

    terrio's `network_stats` and GDAL's network statistics (with `CPL_VSIL_NETWORK_STATS_ENABLED`)
    count alike: every response, its body's bytes.

    Args:
        tool: `terrio` or `gdal`.

    Returns:
        `requests`, and every byte as `read_bytes`, the open's included; `open_bytes` is 0.
    """
    if tool == "terrio":
        import terrio

        s = terrio.network_stats()
        return {"requests": s["request_count"], "open_bytes": 0, "read_bytes": s["received_bytes"]}
    from osgeo import gdal

    methods = json.loads(gdal.NetworkStatsGetAsSerializedJSON() or "{}").get("methods", {})
    return {"requests": sum(m["count"] for m in methods.values()), "open_bytes": 0,
            "read_bytes": sum(m.get("downloaded_bytes", 0) for m in methods.values())}


def _harness_output(name: str) -> bool:
    """Whether a file in the fixture directory is the harness's own: a results file or writes.

    Args:
        name: The file's name.

    Returns:
        True for `results-*.jsonl`, `.writes-*` and the uploads in progress (`.put-*`), which listings leave out.
    """
    return name.startswith((".writes-", ".put-")) or name.startswith("results-") and name.endswith(".jsonl")


@functools.lru_cache(maxsize=256)
def _bucket_entries(root: str, prefix: str, delimiter: str) -> tuple[tuple[str, int | None], ...]:
    """The sorted `(key, size)` entries a listing of `prefix` pages through (None for a common prefix).

    Cached: the fixtures do not change during a run, so a listing's later pages are slices of
    one walk instead of walks of their own inside timed requests. `root` is in the key, so each
    served directory has its own entries.

    Args:
        root: The served directory, absolute.
        prefix: The listing's key prefix.
        delimiter: Empty, or `/` for one level.

    Returns:
        The entries, sorted by key.
    """
    top = os.path.normpath(os.path.join(root, os.path.dirname(prefix)))

    def key(path):
        return os.path.relpath(path, root).replace(os.sep, "/")

    def scan(d, top_level, ancestors=frozenset()):
        """`(key, size)` below `d` (None for a common prefix): at the top, what the prefix names.

        A link back to a directory being listed (an ancestor) is not followed; two names of one
        directory both list it, as both serve it.
        """
        try:
            st = os.stat(d)
            if (st.st_dev, st.st_ino) in ancestors:
                return
            ancestors = ancestors | {(st.st_dev, st.st_ino)}
            listing = list(os.scandir(d))
        except OSError:
            return
        for e in listing:
            k = key(e.path)
            if top_level and not k.startswith(prefix) or _harness_output(e.name):
                continue
            try:
                if not e.is_dir():
                    yield k, e.stat().st_size
                elif top_level and delimiter == "/":
                    if next(scan(e.path, False, ancestors), None):  # S3 has no empty prefixes
                        yield k + "/", None
                else:
                    yield from scan(e.path, False, ancestors)
            except OSError:  # a dangling link
                continue

    if prefix.startswith("/") or ".." in prefix.split("/"):  # nothing out of the bucket, and no scan
        return ()
    return tuple(sorted(scan(top, True)))


def _listing(root: str, query: dict[str, list[str]], bucket: str = BUCKET, fresh: bool = False) -> bytes:
    """An S3 ListObjects answer (v1 or v2) for the files under `root`, as the bucket's keys.

    Keys start with `prefix`. Without a delimiter every file below is a key; with `delimiter=/`,
    a subdirectory is one common prefix. Pages hold `max-keys` entries (0 to 1,000, 1,000 by
    default) after `continuation-token`, `start-after` or `marker`, the last entry of the previous
    page: a marker inside a common prefix is compared as a key, not rolled up into the prefix as
    S3 does. Paths are not resolved, as `translate_path` serves them: a store that is a symbolic
    link lists as a directory of the bucket, a link loop is listed once, and a dangling link not at
    all. A query parameter that is not a listing's is refused, as a sub-resource (`?location`).

    Args:
        root: The served directory.
        query: The request's parsed query.
        bucket: The bucket's name, which the answer repeats.
        fresh: Walk the directory, not the cached walk (a bucket whose objects change during a run).

    Returns:
        The `ListBucketResult` XML.

    Raises:
        ValueError: For a `max-keys` that is not a non-negative integer, a delimiter other than
            `/`, an `encoding-type` (keys are sent as they are), or another query parameter.
    """
    from xml.sax.saxutils import escape

    q = {k: v[0] for k, v in query.items()}
    if unknown := set(q) - {"prefix", "delimiter", "list-type", "max-keys", "continuation-token", "start-after", "marker", "fetch-owner", "encoding-type"}:
        raise ValueError(f"{', '.join(sorted(unknown))}: not a listing")
    prefix, delimiter, v2 = q.get("prefix", ""), q.get("delimiter", ""), q.get("list-type") == "2"
    after = q.get("continuation-token") or q.get("start-after") or q.get("marker") or ""
    limit = min(1000, int(q.get("max-keys", 1000)))
    if limit < 0:
        raise ValueError(f"max-keys {limit}: must not be negative")
    if delimiter not in ("", "/"):
        raise ValueError(f"delimiter {delimiter!r}: only '/' is supported")
    if "encoding-type" in q:
        raise ValueError("encoding-type is not supported")
    entries = (_bucket_entries.__wrapped__ if fresh else _bucket_entries)(os.path.abspath(root), prefix, delimiter)
    rest = entries[bisect.bisect_right(entries, after, key=lambda x: x[0]):]
    page = rest[:limit]
    more = limit > 0 and len(rest) > len(page)  # S3 answers max-keys=0 with an empty, final page
    contents = "".join(f"<Contents><Key>{escape(k)}</Key><LastModified>2026-01-01T00:00:00.000Z</LastModified>"
                       f'<ETag>"0"</ETag><Size>{n}</Size><StorageClass>STANDARD</StorageClass></Contents>' for k, n in page if n is not None)
    prefixes = "".join(f"<CommonPrefixes><Prefix>{escape(k)}</Prefix></CommonPrefixes>" for k, n in page if n is None)
    nxt = f"<{'NextContinuationToken' if v2 else 'NextMarker'}>{escape(page[-1][0])}</{'NextContinuationToken' if v2 else 'NextMarker'}>" if more and page else ""
    return ('<?xml version="1.0" encoding="UTF-8"?><ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">'
            f"<Name>{bucket}</Name><Prefix>{escape(prefix)}</Prefix><KeyCount>{len(page)}</KeyCount><MaxKeys>{limit}</MaxKeys>"
            f"<Delimiter>{escape(delimiter)}</Delimiter><IsTruncated>{str(more).lower()}</IsTruncated>{nxt}"
            f"{contents}{prefixes}</ListBucketResult>").encode()


def _sample_requests(log: list[tuple[float, float, int, str]], t0: float) -> list[tuple[float, float, int, str]]:
    """The requests a sample started from its timed open on.

    Every one counts, wherever it points: probes outside the fixture's path (GDAL 3.13.3's Zarr
    asks for `<dimension>/zarr.json` beside a v3 store), bucket listings, and any after the read
    (a close). The warm-up's requests end before `t0`, and none to a `_warmup` path or prefix
    counts. `perf_counter` is one monotonic clock for every process (`CLOCK_MONOTONIC` on Linux),
    so the worker's times order with the server's request starts.

    Args:
        log: The server's log since the sample began: `(start, end, bytes, path)`.
        t0: When the worker started its timed open.

    Returns:
        The requests that started at or after `t0`, but the warm-up file's.
    """
    return [x for x in log if x[0] >= t0 and "_warmup" not in x[3]]


# The simulated link that `--bandwidth-mbps` limits: one budget shared by every connection, so a
# tool cannot exceed it by opening more connections. Each piece of a body reserves its
# transmission time on the link, after the pieces reserved before it.
_link = threading.Lock()
_link_free = 0.0


def _transmit(n: int, rate: float, continued: bool) -> None:
    """Waits until `n` bytes have crossed the shared link at `rate` bytes per second.

    Args:
        n: The bytes about to be sent.
        rate: The link's bytes per second.
        continued: Whether the same response sent a piece before. Its next piece may then
            start up to one piece's time in the past, so that the sender's own wake-up and
            write do not leave the link idle between its pieces; a stalled sender regains at
            most that one piece. A response's first piece starts no earlier than now.
    """
    global _link_free
    with _link:
        now = time.perf_counter()
        _link_free = max(now - n / rate if continued else now, _link_free) + n / rate
        done = _link_free
    time.sleep(max(0.0, done - time.perf_counter()))


class _Handler(SimpleHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    # TCP_NODELAY: the headers and the body go out in separate writes, so with Nagle's algorithm
    # a small body waits for the client's delayed ACK of the headers (~40 ms on Linux).
    disable_nagle_algorithm = True
    latency = 0.02
    rate = 0.0  # bytes per second of the shared link; 0 is unlimited
    write_root: str | None = None  # the directory `WRITE_BUCKET` is; None: no uploads are taken

    def log_message(self, *args):
        pass

    def do_HEAD(self):
        self._serve(True)

    def do_GET(self):
        self._serve(False)

    def _serve(self, head: bool) -> None:
        """Answers a GET or HEAD request, with byte ranges, after the simulated round-trip time.

        Args:
            head: Whether the request is a HEAD request (no body).
        """
        global _busy
        t0 = time.perf_counter()
        sent = 0
        with _lock:
            _busy += 1
        try:
            time.sleep(self.latency)
            url = urllib.parse.urlsplit(self.path)
            written = url.path.rstrip("/") == f"/{WRITE_BUCKET}" or url.path.startswith(f"/{WRITE_BUCKET}/")  # the uploads' bucket
            if written and not self.write_root:  # no run's writes directory: nothing to list or read
                self.send_error(404, "NoSuchBucket")
                return
            if url.path.rstrip("/") in (f"/{BUCKET}", f"/{WRITE_BUCKET}"):  # the bucket: a HEAD finds it, a GET lists it
                try:
                    query = urllib.parse.parse_qs(url.query, keep_blank_values=True)
                    if head:
                        body = b""
                    elif written:  # its objects change during a run: walked each time, the read bucket's cache left alone
                        body = _listing(self.write_root, query, WRITE_BUCKET, fresh=True)
                    else:
                        body = _listing(self.directory, query)
                except ValueError as exc:
                    self.send_error(400, str(exc))
                    return
                self.send_response(200)
                self.send_header("Content-Type", "application/xml")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                if not head:
                    self.wfile.write(body)
                    sent = len(body)
                return
            path = self._write_path(url.path) if written else self.translate_path(self.path.removeprefix("/" + BUCKET) if self.path.startswith(f"/{BUCKET}/") else self.path)
            if not path or not os.path.isfile(path):
                self.send_error(404)
                return
            size = os.path.getsize(path)
            start, end, status = 0, size - 1, 200
            rng = self.headers.get("Range", "")
            if rng.startswith("bytes="):
                try:
                    a, sep, b = rng[6:].partition("-")
                    if not sep or (not a and not b) or (a and not a.isdigit()) or (b and not b.isdigit()):
                        raise ValueError("unsupported range")
                    start, end = (max(0, size - int(b)), size - 1) if a == "" else (int(a), min(size - 1, int(b)) if b else size - 1)
                    if start > end or start >= size:
                        raise ValueError("unsatisfiable range")
                except ValueError:
                    self.send_response(416)
                    self.send_header("Content-Range", f"bytes */{size}")
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                status = 206
            self.send_response(status)
            self.send_header("Content-Length", str(end - start + 1))
            self.send_header("Accept-Ranges", "bytes")
            if status == 206:
                self.send_header("Content-Range", f"bytes {start}-{end}/{size}")
            self.end_headers()
            if not head:
                # In 1 MiB pieces: without `VmHWM`, a worker's peak memory is `ru_maxrss`,
                # which can include the runner's, so whole-file answers held here would inflate it.
                # On a limited link, 64 KiB pieces share it between connections more evenly.
                rate = self.rate  # once: `run` resets it on exit, possibly mid-response
                step = 1 << 16 if rate else 1 << 20
                with open(path, "rb") as f:
                    f.seek(start)
                    while sent < end - start + 1 and (piece := f.read(min(step, end - start + 1 - sent))):
                        if rate:
                            _transmit(len(piece), rate, sent > 0)
                        self.wfile.write(piece)
                        sent += len(piece)
        finally:
            with _lock:
                _log.append((t0, time.perf_counter(), sent, self.path))
                _busy -= 1
                _lock.notify_all()

    def _write_path(self, url_path: str) -> str | None:
        """The file an object of `WRITE_BUCKET` is stored as.

        Args:
            url_path: The request's path, `/perf-matrix-out/<key>`.

        Returns:
            The path under `write_root`, or `None` when there is no such directory, the path is
            not in `WRITE_BUCKET` or the key leaves it.
        """
        if not self.write_root or not url_path.startswith(f"/{WRITE_BUCKET}/"):
            return None
        root = os.path.abspath(self.write_root)
        path = os.path.normpath(os.path.join(root, urllib.parse.unquote(url_path.removeprefix(f"/{WRITE_BUCKET}")).lstrip("/")))
        return path if path.startswith(root + os.sep) else None

    def _answer(self, status: int, body: bytes = b"", **headers: str) -> None:
        """Sends a short answer.

        Args:
            status: The status code.
            body: The body.
            **headers: Extra headers.
        """
        self.send_response(status)
        for k, v in headers.items():
            self.send_header(k, v)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        if body:
            self.wfile.write(body)

    def do_PUT(self):
        self._upload("PUT")

    def do_POST(self):
        self._upload("POST")

    def do_DELETE(self):
        self._upload("DELETE")

    def _upload(self, method: str) -> None:
        """Takes an object or a part of a multipart upload, starts or ends a multipart upload, or
        deletes an object or an upload, after the simulated round-trip time.

        An object appears whole, once its body has arrived, as on S3: the body goes to a `.put-*`
        file, which then replaces the object. The log's bytes are the request body's.

        Args:
            method: `PUT`, `POST` or `DELETE`.
        """
        global _busy
        t0 = time.perf_counter()
        got = 0
        with _lock:
            _busy += 1
        try:
            url = urllib.parse.urlsplit(self.path)
            q = {k: v[0] for k, v in urllib.parse.parse_qs(url.query, keep_blank_values=True).items()}
            target, root = self._write_path(url.path), os.path.abspath(self.write_root or "")
            if "chunked" in self.headers.get("Transfer-Encoding", "").lower() or target is None:
                self.close_connection = True  # its body is not read
                if target is None:
                    self.send_error(403)
                else:
                    self.send_error(501, "chunked uploads are not supported")
                return
            # ids and numbers go into paths: the ones this server issues and S3 allows, nothing else
            if ("uploadId" in q and not re.fullmatch(r"[0-9a-f]{32}", q["uploadId"])) or ("partNumber" in q and not (q["partNumber"].isdigit() and "uploadId" in q)):
                self.close_connection = True
                self.send_error(400, "uploadId and partNumber: as the server issued them")
                return
            parts = os.path.join(root, f".put-{q.get('uploadId')}.d")
            if "uploadId" in q and method in ("PUT", "POST"):  # an upload of this key that is open
                try:
                    known = Path(parts, "key").read_text() == url.path
                except OSError:
                    known = False
                if not known:
                    self.close_connection = True
                    self.send_error(404, "NoSuchUpload")
                    return
            temp = None  # where a body is stored first: it replaces its object or part once whole
            if (method == "POST" and "uploadId" in q) or (method == "PUT" and not url.path.endswith("/")):
                temp = os.path.join(parts if "partNumber" in q else root, f".put-{uuid.uuid4().hex}")
            body, remaining, rate = b"", int(self.headers.get("Content-Length", 0)), self.rate
            try:
                with open(temp, "wb") if temp and method == "PUT" else contextlib.nullcontext() as sink:
                    while remaining and (piece := self.rfile.read(min(1 << 20, remaining))):
                        remaining -= len(piece)
                        got += len(piece)
                        if rate:
                            _transmit(len(piece), rate, got > len(piece))
                        if sink:
                            sink.write(piece)
                        else:
                            body += piece  # a POST's list of parts
            except BaseException:  # a connection reset: nothing of the body stays, the object it was to replace does
                if temp and os.path.exists(temp):
                    os.unlink(temp)
                raise
            if remaining:  # the client went away: an aborted upload is not an object
                if temp and os.path.exists(temp):
                    os.unlink(temp)
                self.close_connection = True
                self.send_error(400, "IncompleteBody")
                return
            time.sleep(self.latency)
            if method == "PUT" and "partNumber" in q:  # a part sent again replaces the first, once whole
                os.replace(temp, os.path.join(parts, q["partNumber"]))
                self._answer(200, ETag='"0"')
            elif method == "PUT" and url.path.endswith("/"):  # an empty "directory" object (GDAL's Zarr)
                os.makedirs(target, exist_ok=True)
                self._answer(200, ETag='"0"')
            elif method == "PUT":
                os.makedirs(os.path.dirname(target), exist_ok=True)
                os.replace(temp, target)
                self._answer(200, ETag='"0"')
            elif method == "POST" and "uploads" in q:
                upload = uuid.uuid4().hex
                os.makedirs(os.path.join(root, f".put-{upload}.d"))
                Path(root, f".put-{upload}.d", "key").write_text(url.path)  # the upload is of this key alone
                self._answer(200, f"<InitiateMultipartUploadResult><UploadId>{upload}</UploadId></InitiateMultipartUploadResult>".encode())
            elif method == "POST" and "uploadId" in q:
                listed = [n.decode() for n in re.findall(rb"<PartNumber>(\d+)</PartNumber>", body)]  # in the order the tool lists them
                if not listed or not all(os.path.isfile(os.path.join(parts, n)) for n in listed):  # the upload stays, as on S3
                    self.send_error(400, "InvalidPart")
                    return
                os.makedirs(os.path.dirname(target), exist_ok=True)
                with open(temp, "wb") as out:
                    for n in listed:
                        with open(os.path.join(parts, n), "rb") as piece_file:
                            shutil.copyfileobj(piece_file, out, 1 << 20)
                os.replace(temp, target)
                shutil.rmtree(parts)
                self._answer(200, b'<CompleteMultipartUploadResult><ETag>"0"</ETag></CompleteMultipartUploadResult>')
            elif method == "DELETE":
                if "uploadId" in q:
                    shutil.rmtree(parts, ignore_errors=True)
                elif os.path.isfile(target):
                    os.unlink(target)
                self._answer(204)
            else:
                self.send_error(501)
        finally:
            with _lock:
                _log.append((t0, time.perf_counter(), got, self.path))
                _busy -= 1
                _lock.notify_all()


def rounds(log: list[tuple[float, float, int, str]]) -> int:
    """The sequential rounds of HTTP requests in a log.

    A request that starts after every request of the current round has ended waited for them, so it
    opens a new round.

    Args:
        log: `(start, end, bytes, path)` of each request.

    Returns:
        The number of rounds.
    """
    n, end = 0, -1.0
    for s, e, *_ in sorted(log):
        if s >= end:
            n += 1
            end = e
        else:
            end = max(end, e)
    return n


# A format's `threads4` access is measured with each of these numbers of reading threads, as
# `threads1` to `threads8`: each thread opens its own handle and reads every Nth of the 16 parts.
THREAD_COUNTS = (1, 2, 4, 8)


def accesses(fmt) -> list[str]:
    """A format's access patterns, with its `threads4` expanded to one per `THREAD_COUNTS`.

    Args:
        fmt: The format's class.

    Returns:
        The names of the access patterns `run` measures by default and accepts.
    """
    return [a for x in fmt.ACCESS for a in ([f"threads{n}" for n in THREAD_COUNTS] if x == "threads4" else [x])]


def threads(access: str) -> int:
    """The number of reading threads of an access pattern.

    Args:
        access: The access pattern, such as `threads8`.

    Returns:
        N for `threadsN`, 0 for a read in the calling thread.
    """
    return int(access.removeprefix("threads")) if access.startswith("threads") else 0


# =============================================================================================
# JavaScript: readers in Node.js (`run --js`), timed by js/bench/matrix.mjs


JS_SCRIPT = Path(__file__).resolve().parent.parent / "js" / "bench" / "matrix.mjs"
# A format's Node.js readers: terrio's lean WebAssembly module (`terrio_js`: terrio-js/cog, /zarr,
# /geoparquet), its full module (`terrio_js_full`: terrio-js) and the reference JavaScript library.
JS_TOOLS = {"geotiff": ("terrio_js", "terrio_js_full", "geotiff_js"), "zarr": ("terrio_js", "terrio_js_full", "zarrita"),
            "geoparquet": ("terrio_js", "terrio_js_full", "hyparquet")}
# The full module's other builds, from the package `node js/build.mjs` builds (`--js-web`).
JS_WEB_TOOLS = ("terrio_js_threads", "terrio_js_memory64")
JS_NAMES = ("terrio_js", "terrio_js_full", *JS_WEB_TOOLS, "geotiff_js", "zarrita", "hyparquet")
OTHER_TOOLS = (*JS_NAMES, "odc_geo")  # the tools beside terrio and GDAL: each has its own ratio to GDAL's time
JS_SOURCES = ("local", "cold", "http", "s3")  # what the Node.js readers read (not `s3-public`)


def js_items(fmt: str, access: str, meta: dict) -> list[dict]:
    """The parts a Node.js reader reads in an access pattern: those the format's Python readers read.

    Args:
        fmt: `geotiff`, `zarr` or `geoparquet`.
        access: The access pattern (`threads4` for every thread count).
        meta: What the format's `meta` returned for the fixture.

    Returns:
        One item per part, as js/bench/matrix.mjs takes them.
    """
    if fmt == "geoparquet":
        if boxes := GeoParquet.bboxes({"bbox": 1, "bbox16": 16, "threads4": 16}.get(access, 0)):
            return [{"bbox": list(b)} for b in boxes]
        if access == "columns":
            return [{"columns": GeoParquet.COLUMNS}]
        if access == "where":
            return [{"where": [GeoParquet.WHERE_COLUMN, GeoParquet.WHERE_BELOW]}]
        return [{}]
    if n := {"window": 1, "windows16": 16, "threads4": 16}.get(access):
        return [{"window": list(w)} for w in windows(meta["size"], n)]
    if access == "overview":  # the overview GDAL reads a decimation by 8 from, whole
        return [{"overview": [meta["xsize"] // 8, meta["ysize"] // 8]}]  # the size the Python readers ask for
    return [{"band": 6}] if access == "band" else [{}]


def js_url(src: str) -> str:
    """The URL or path a Node.js reader opens for a case's source.

    The Node.js readers have no S3 client: they read an S3 source as the path-style URL of the
    harness's server (`AWS_S3_ENDPOINT`, which an S3 sample's environment holds), unsigned.

    Args:
        src: A local path, an HTTP URL or an `s3://` URL.

    Returns:
        The path, or the HTTP URL.
    """
    if not src.startswith("s3://"):
        return src
    return f"http://{os.environ['AWS_S3_ENDPOINT']}/{src.removeprefix('s3://')}"


def _run_node(cmd: list[str], prctl, cold_path: str | None) -> tuple[int, str, str, dict]:
    """Runs Node.js to its end; for a cold read, drops the fixture from the page cache between the warm-up and the read.

    Args:
        cmd: The command: node, js/bench/matrix.mjs and its job.
        prctl: libc's `prctl`, or None: with it Node.js dies with this process (`PR_SET_PDEATHSIG`).
        cold_path: The fixture to evict once the script says `ready` (it then waits for `go`), or None.

    Returns:
        Its exit status, standard output and standard error, and the eviction's counts (`cache_pages`,
        `resident_before`, `resident_after`) for a cold read.
    """
    hook = (lambda: prctl(1, 9)) if prctl else None  # PR_SET_PDEATHSIG, SIGKILL
    if cold_path is None:
        p = subprocess.run(cmd, capture_output=True, text=True, preexec_fn=hook)
        return p.returncode, p.stdout, p.stderr, {}
    cold = {}
    with tempfile.TemporaryFile("w+") as err:  # a file, not a pipe that a chatty process could fill
        p = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=err, text=True, preexec_fn=hook)
        try:
            out = p.stdout.readline()
            if out.strip() == "ready":
                cold = evict(Path(cold_path))
                p.stdin.write("go\n")
                p.stdin.flush()
                out = ""
            out += p.stdout.read()
        except BrokenPipeError:  # it died after `ready`: reported with its status
            out = ""
        except BaseException:
            p.kill()
            raise
        finally:
            with contextlib.suppress(BrokenPipeError):
                p.stdin.close()
            code = p.wait()
        err.seek(0)
        return code, out, err.read(), cold


def js_worker(spec: dict) -> dict:
    """Reads one case in Node.js: one sample of a JavaScript reader, as `worker`'s.

    js/bench/matrix.mjs times the warm-up (`init`, the module or library loaded), the open and
    the read in its own process, and takes its bytes (`rchar`) and peak memory (`VmHWM`); this
    process then hashes and sums the values it wrote, as `worker` does a Python reader's. A
    table's values are its `id` (else `value`) column alone, so a table case has no digest and
    matches by sum and count at most. Node.js dies with this worker (`PR_SET_PDEATHSIG`). A cold
    read is the Rust program's protocol: the script says `ready` after its warm-up, this process
    evicts the fixture and answers `go`.

    Args:
        spec: As `worker`'s; the environment's `TERRIO_JS_PKG` is the directory of terrio's Node.js
            builds, `TERRIO_JS_WEB` that of the web package (the threads and memory64 builds), and
            the S3 sample's `AWS_S3_ENDPOINT` the server an `s3://` source is read from.

    Returns:
        The sample, as `worker`'s.

    Raises:
        RuntimeError: A public S3 source, or the reader's failure: what js/bench/matrix.mjs
            reports, such as a read the library cannot do.
    """
    import numpy as np

    n = threads(spec["access"])
    if "local_copy" in spec:
        raise RuntimeError(f"{spec['tool']}: the Node.js readers do not read public S3 objects")
    src, cold = js_url(spec["src"]), bool(spec.get("cold"))
    # The runner's directory for the values, which it removes after this process ends, even killed
    # at its timeout; called alone, this process's own.
    given = spec.get("values_dir")
    with contextlib.nullcontext(given) if given else tempfile.TemporaryDirectory() as d:
        js_dir = JS_SCRIPT.parents[1]
        job = {"tool": spec["tool"], "format": spec["format"], "src": src, "warm": src.rsplit("/", 1)[0] + "/_warmup" + FORMATS[spec["format"]].EXT,
               "items": js_items(spec["format"], "threads4" if n else spec["access"], spec["meta"]), "threads": n, "cold": cold,
               "pkg": os.environ.get("TERRIO_JS_PKG", str(js_dir / "pkg-node")), "web": os.environ.get("TERRIO_JS_WEB", str(js_dir / "pkg")),
               "out": f"{d}/values"}
        prctl = _libc().prctl if sys.platform.startswith("linux") else None
        code, stdout, stderr, evicted = _run_node(["node", str(JS_SCRIPT), json.dumps(job)], prctl, spec["src"] if cold else None)
        if code:
            raise RuntimeError((stderr.strip().splitlines() or [f"node exit {code}"])[-1][:300])
        r = json.loads(stdout.strip().splitlines()[-1])
        with open(job["out"], "rb") as f:
            out = [np.fromfile(f, it["dtype"], math.prod(it["shape"])).reshape(it["shape"]) for it in r.pop("items")]
    sums = [checksum(a) for a in out]
    return {**evicted, **r, "sum": sum(s[0] for s in sums), "n": sum(s[1] for s in sums),
            "digest": None if spec["format"] == "geoparquet" else digest(out)}


# =============================================================================================
# Worker: one fresh process per sample, so caches, pools and counters start empty.


PROC_IO = Path("/proc/self/io")  # Linux: bytes a process read, for local sources
PROC_STATUS = Path("/proc/self/status")  # Linux: `VmHWM`, a process's peak resident memory since exec


def peak_rss_mb() -> float:
    """This process's peak resident memory, in MiB.

    Linux's `ru_maxrss` carries the parent's memory over fork and exec, so a worker's would include
    the runner's. `VmHWM`, the resident peak of the fresh memory map exec gave the worker, is its
    own; without `VmHWM` (no /proc), `ru_maxrss`.

    Returns:
        The peak, in MiB.
    """
    try:
        line = next(x for x in PROC_STATUS.read_text().splitlines() if x.startswith("VmHWM:"))
        return int(line.split()[1]) / 1024  # in kB
    except (OSError, StopIteration):
        return resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / (1024**2 if sys.platform == "darwin" else 1024)


def _rchar(local: bool) -> int:
    """The bytes this process has read so far (Linux's `rchar`).

    Args:
        local: Whether the source is a local path: an HTTP source counts 0, as the server counts its bytes.

    Returns:
        The bytes read.
    """
    if not local:  # over HTTP the runner counts the bytes the server sent
        return 0
    return _proc_io()["rchar"]


def _proc_io() -> dict[str, int]:
    """This process's I/O counters (Linux).

    Returns:
        The counters by name: `rchar` counts the bytes the process read, `read_bytes` those it
        read from a block device.
    """
    return {k: int(v) for k, v in (line.split(": ") for line in PROC_IO.read_text().splitlines())}


def _files(path: Path) -> list[Path]:
    """A fixture's files.

    Args:
        path: The fixture: a file or a directory store such as Zarr's.

    Returns:
        The fixture itself, or every file under the directory.
    """
    return [path] if path.is_file() else sorted(f for f in path.rglob("*") if f.is_file())


@functools.cache
def _libc():
    """The C library, with the argument types of the calls `_resident_pages` makes.

    Returns:
        The library, loaded and configured once per process.
    """
    import ctypes

    libc = ctypes.CDLL(None, use_errno=True)
    libc.mmap.restype = ctypes.c_void_p
    libc.mmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_long]
    libc.munmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
    libc.mincore.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_void_p]
    return libc


def _resident_pages(fd: int, size: int) -> int:
    """How many pages of an open file are in the OS page cache (Linux's `mincore`).

    Args:
        fd: The file's descriptor.
        size: The file's size in bytes, more than 0.

    Returns:
        The number of its pages in the page cache.
    """
    import ctypes

    libc = _libc()
    # Mapping a file reads none of it; mincore then tells which of its pages are cached.
    addr = libc.mmap(None, size, 1, 1, fd, 0)  # PROT_READ, MAP_SHARED
    if addr in (None, ctypes.c_void_p(-1).value):
        raise OSError(ctypes.get_errno(), "mmap failed")
    try:
        vec = (ctypes.c_ubyte * -(-size // resource.getpagesize()))()
        if libc.mincore(ctypes.c_void_p(addr), size, vec):
            raise OSError(ctypes.get_errno(), "mincore failed")
        return sum(v & 1 for v in vec)
    finally:
        libc.munmap(ctypes.c_void_p(addr), size)


def evict(path: Path) -> dict:
    """Drops a fixture's files from the OS page cache, without root, and counts what stayed.

    Each file is flushed first, because `POSIX_FADV_DONTNEED` does not drop dirty pages, which a
    file just written has. Nor does it drop pages that another process maps: `resident_after`
    counts those.

    Args:
        path: The fixture: a file or a directory store.

    Returns:
        `cache_pages`, the files' pages, and `resident_before` and `resident_after`, those of them
        in the page cache before and after the eviction.
    """
    pages = before = after = 0
    for f in _files(path):
        fd = os.open(f, os.O_RDONLY)
        try:
            size = os.fstat(fd).st_size
            if not size:
                continue
            os.fsync(fd)
            pages += -(-size // resource.getpagesize())
            before += _resident_pages(fd, size)
            os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
            after += _resident_pages(fd, size)
        finally:
            os.close(fd)
    return {"cache_pages": pages, "resident_before": before, "resident_after": after}


def rewarm(path: Path) -> None:
    """Reads a fixture's files through, into the page cache: a warm read in a run with cold ones.

    Args:
        path: The fixture: a file or a directory store.
    """
    for f in _files(path):
        with open(f, "rb") as h:
            while h.read(1 << 24):
                pass


RUST_FORMATS = ("geotiff", "zarr", "geoparquet", "warped-vrt")  # the formats the `rust` tool (`--rust`) reads


def rust_spec(spec: dict) -> dict:
    """What the `rust` tool's program (`crates/terrio/examples/perf_matrix_reader.rs`) reads for a case.

    The items are the format's `reader`'s, in order: GeoTIFF's windows, whole raster and
    decimation by 8 (`overview`); a warped VRT's rows of tiles, each item a row's windows; Zarr's
    windows, whole array and band 6; GeoParquet's bboxes,
    columns, whole file and `where` (terrio's SQL, as terrio's reader runs it).

    Args:
        spec: The worker's spec of the case.

    Returns:
        The program's spec: `kind` (`raster` or `table`), `src`, `warm` (the warm-up file),
        `threads` (0 for a read in one thread) and `items`.
    """
    fmt, src, meta, n_threads = spec["format"], spec["src"], spec["meta"], threads(spec["access"])
    access = "threads4" if n_threads else spec["access"]  # every threadsN reads threads4's 16 parts, as the Python readers do
    parts = {"window": 1, "windows16": 16, "bbox": 1, "bbox16": 16, "threads4": 16}.get(access)
    if fmt == "warped-vrt":  # a row of tiles per item, as WarpedVrt.reader's
        kind = "raster"
        items = [{"windows": [list(w) for w in row]} for row in WarpedVrt.rows(meta)]
    elif fmt == "geoparquet":
        kind = "table"
        layer = src.rsplit("/", 1)[-1].removesuffix(GeoParquet.EXT)
        items = ([{"bbox": list(b)} for b in GeoParquet.bboxes(parts)] if parts
                 else [{"columns": GeoParquet.COLUMNS}] if access == "columns"
                 else [{"sql": f"SELECT * FROM {layer} WHERE {GeoParquet.WHERE}"}] if access == "where" else [{}])
    else:
        kind = "raster"
        items = ([{"window": list(w)} for w in windows(meta["size"], parts)] if parts
                 else [{"size": [meta["xsize"] // 8, meta["ysize"] // 8]}] if access == "overview"
                 else [{"bands": [6]}] if access == "band" else [{}])
    warm = src.rsplit("/", 1)[0] + "/_warmup" + FORMATS[fmt].EXT
    return {"kind": kind, "src": src, "warm": warm, "threads": n_threads, "items": items}


def _rust_worker(spec: dict) -> dict:
    """One sample of the `rust` tool: its program reads the case, this worker checks the values.

    The program (`PERF_MATRIX_RUST`) reads the warm-up file and says `ready`; the worker then
    evicts a cold fixture, takes `t0` and lets it read. On Linux it dies with the worker, as
    `Cli`'s commands do. Times, `rchar`, block-device bytes and
    peak memory are the program's own; the values it sends after them are summed and hashed here,
    as the other tools' are.

    Args:
        spec: The worker's spec of the case.

    Returns:
        The sample, as `worker`'s.

    Raises:
        RuntimeError: The program failed: its exit status and last line of standard error.
    """
    import io

    import numpy as np

    src, local = spec["src"], spec["src"].startswith("/")
    hook = None
    if sys.platform.startswith("linux"):  # a timed-out worker's program does not read on into the next sample
        parent, prctl = os.getpid(), _libc().prctl

        def hook():
            prctl(1, 9)  # PR_SET_PDEATHSIG, SIGKILL
            if os.getppid() != parent:  # the worker died before the call
                os._exit(1)

    with tempfile.TemporaryFile() as err:
        p = subprocess.Popen([os.environ["PERF_MATRIX_RUST"], json.dumps(rust_spec(spec))],
                             stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=err, preexec_fn=hook)
        r, out, cold, t0 = None, [], {}, 0.0
        try:
            if p.stdout.readline() == b"ready\n":
                cold = evict(Path(src)) if spec.get("cold") else {}
                t0 = time.perf_counter()
                try:
                    p.stdin.write(b"go\n")
                    p.stdin.flush()
                except BrokenPipeError:  # it died after `ready`: reported with its exit status below
                    pass
                r = json.loads(p.stdout.readline() or "null")
                while r is not None and (head := p.stdout.read(8)):
                    n = int.from_bytes(head, "little")
                    buf = p.stdout.read(n)
                    if len(head) < 8 or len(buf) < n:  # cut short: reported with the program's exit status below
                        r = None
                        break
                    if buf.startswith(b"\x93NUMPY"):
                        out.append(np.load(io.BytesIO(buf)))
                    else:
                        import pyarrow as pa

                        out.append(pa.ipc.open_stream(buf).read_all())
        except BaseException:
            p.kill()  # a program blocked on a full stdout pipe would never exit
            raise
        finally:
            try:
                p.stdin.close()
            except BrokenPipeError:  # "go" still buffered for a program that exited
                pass
            code = p.wait()
        if code or r is None:
            err.seek(0)
            last = (err.read().decode(errors="replace").strip().splitlines() or [""])[-1][:300]
            raise RuntimeError(f"perf_matrix_reader exit {code}: {last}")
    (c0, d0), (c1, _), (c2, d2) = r["io"]
    check = table_checksum if spec["format"] == "geoparquet" else checksum
    sums = [check(x) for x in out]
    return {
        **({**cold, "disk_bytes": d2 - d0} if cold else {}),
        "init_s": r["init_s"],
        "open_s": r["open_s"],
        "read_s": r["read_s"],
        "open_bytes": c1 - c0 if local else 0,
        "read_bytes": c2 - c1 if local else 0,
        "t0": t0,
        "rss_mb": r["rss_mb"],
        "sum": sum(s[0] for s in sums),
        "n": sum(s[1] for s in sums),
        "digest": digest(out),
    }


def worker(spec: dict) -> dict:
    """Reads one case in this process, timed: one sample of one tool.

    Args:
        spec: The format, tool, source, access pattern and fixture metadata of the case.

    Returns:
        The sample: init, open and read times, bytes, peak memory, and the values' sum and count;
        for a cold read, also the fixture's pages in the page cache before and after the
        eviction, and `disk_bytes`: what this process read from block devices during the open
        and read. It counts any file read then (a library or data file loaded on first use), so
        it is an upper bound on the fixture's storage reads, not a measure of them alone.
    """
    from concurrent.futures import ThreadPoolExecutor

    if spec["tool"] in JS_NAMES:
        return js_worker(spec)
    if spec["tool"] == "rust":
        return _rust_worker(spec)
    fmt = FORMATS[spec["format"]]
    src, access = spec["src"], spec["access"]
    local = src.startswith("/")
    # `base` is another terrio build, found first on PYTHONPATH; `native`, terrio's command-line
    # binary, named by its environment; `gdal_allcpus` is GDAL in its second configuration, set by its environment
    tool = {"base": "terrio", "native": "terrio", "gdal_allcpus": "gdal"}.get(spec["tool"], spec["tool"])
    n_threads = threads(access)
    ti = time.perf_counter()
    # A format reads its 16 parts for `threads4`; any thread count reads the same parts.
    open_, items, check, (warm_open, warm_read) = fmt.reader(tool, "threads4" if n_threads else access, spec["meta"])
    # A process's first open and read pays one-time costs (library initialization, thread pools):
    # measured on a tiny file apart from the case, as `init`.
    # The warm-up file has the format's extension, or for a format of several file types, the fixture's.
    ext = fmt.warmup_ext(src) if hasattr(fmt, "warmup_ext") else fmt.EXT
    # A public object's warm-up file is the local one beside the fixture's local copy.
    warm_read(warm_open(spec.get("local_copy", src).rsplit("/", 1)[0] + "/_warmup" + ext))
    # A cold read: the fixture leaves the page cache after the warm-up, so the read starts from storage.
    te = time.perf_counter()  # the eviction is neither `init` nor the read
    cold = {**evict(Path(src)), "disk_bytes": -_proc_io()["read_bytes"]} if spec.get("cold") else {}
    r0 = _rchar(local)
    t0 = time.perf_counter()
    if n_threads:  # a handle per thread, opened in the threads and timed as the read

        # Each job waits for the others to start, so N jobs run on N threads: an idle pool thread
        # would otherwise take a second job.
        started = threading.Barrier(n_threads)

        def job(k):
            started.wait()
            d = open_(src)  # a handle per thread: GDAL datasets are not thread-safe
            return [(i, items[i](d)) for i in range(k, len(items), n_threads)]

        t1, r1 = t0, r0
        with ThreadPoolExecutor(n_threads) as pool:  # a job's exception is raised here
            out = [res for _, res in sorted((x for part in pool.map(job, range(n_threads)) for x in part), key=lambda x: x[0])]
    else:
        ds = open_(src)
        t1, r1 = time.perf_counter(), _rchar(local)
        out = [item(ds) for item in items]
    t2 = time.perf_counter()
    r2 = _rchar(local)
    # A public object's requests reach no server of the runner's: the tool counts them, from process
    # start (the warm-up reads a local file).
    counted = network_counts(tool) if "local_copy" in spec else {}
    if cold:  # block-device bytes of the whole process over the open and read, not only the fixture's
        cold["disk_bytes"] += _proc_io()["read_bytes"]
    # A command's (`Cli`): the timed command's own, which its item returns with the output
    # (`Mcp`'s: a function that ends the session the command ran under, after the timed read)
    rss = max(x[1]() if callable(x[1]) else x[1] for x in out) if getattr(fmt, "CHILD_PROCESS", False) else peak_rss_mb()
    sums = [check(x) for x in out]  # after the timed read and its peak memory, as the digest
    compares = [s[2] for s in sums if len(s) > 2]  # (sum, n, compare): an output compared with GDAL's
    return {
        **({"compare": max(compares, key=_badness)} if compares else {}),
        **cold,
        "init_s": te - ti,
        "open_s": t1 - t0,
        "read_s": t2 - t1,
        # A command under `Mcp`'s server is not this process's child: its bytes are not counted
        **({"open_bytes": r1 - r0, "read_bytes": r2 - r1} if tool == "gdal" or getattr(fmt, "COUNTS_BYTES", True) else {}),
        **counted,
        "t0": t0,  # the runner counts the HTTP requests from here, and drops it
        "rss_mb": rss,
        "sum": sum(s[0] for s in sums),
        "n": sum(s[1] for s in sums),
        # A write's or an operation's output is compared by `check`: only read values are hashed.
        "digest": None if getattr(fmt, "COMPARES_OUTPUT", False) or access in getattr(fmt, "OUTPUT_ACCESS", ()) else digest(out),
    }


# =============================================================================================
# Runner


def _read(path: str) -> str:
    """A text file's content, stripped.

    Args:
        path: The file's path.

    Returns:
        The content, or an empty string when the file cannot be read.
    """
    try:
        return Path(path).read_text().strip()
    except OSError:
        return ""


def machine() -> dict:
    """What the timings depend on: compare ratios across runs only on the same machine."""
    import platform

    cpu = next((line.split(":", 1)[1].strip() for line in _read("/proc/cpuinfo").splitlines() if line.startswith("model name")), platform.processor())
    cgroup = _read("/proc/self/cgroup").rpartition(":")[2]
    ac = [_read(f"{d}/online") for d in Path("/sys/class/power_supply").glob("*") if _read(f"{d}/type") == "Mains"]
    versions = {}
    for mod in ("terrio", "osgeo.gdal", "pyogrio", "zarr"):
        try:
            m = __import__(mod, fromlist=["_"])
            versions[mod] = getattr(m, "__version__", None) or m.VersionInfo("RELEASE_NAME")
        except Exception:  # noqa: BLE001 - absent for this format
            pass
    for dist in ("rasterio", "rioxarray", "odc-geo", "dask", "xarray"):  # not imported: rasterio loads a GDAL of its own
        with contextlib.suppress(importlib.metadata.PackageNotFoundError):
            versions[dist] = importlib.metadata.version(dist)
    return {
        "machine": {
            "cpu": cpu,
            "cpus": len(os.sched_getaffinity(0)) if hasattr(os, "sched_getaffinity") else os.cpu_count(),
            "cpu_quota": _read(f"/sys/fs/cgroup{cgroup}/cpu.max") or None,  # "max" or "<quota> <period>"
            "mem_gb": round(os.sysconf("SC_PAGE_SIZE") * os.sysconf("SC_PHYS_PAGES") / 2**30, 1),
            "os": platform.platform(),
            "on_ac": None if not ac else "1" in ac,
            "load": os.getloadavg()[0],
            "github_runner": os.environ.get("RUNNER_NAME"),
            "versions": versions,
            "time": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        }
    }


COMPARE_TIMEOUT = 900  # seconds at least the runner's comparison of an output may take: --timeout if longer


def _clear_outputs(meta: dict) -> None:
    """Deletes what a killed or failed sample left in a write or copy case's output directory.

    A sample writes `<tool>-<pid>` and `warm-<pid>` files (or Zarr directories); the reference
    outputs, named otherwise, stay.

    Args:
        meta: The case's `meta`: its `out` directory, if any.
    """
    import re
    import shutil

    out = Path(meta["out"]) if isinstance(meta, dict) and meta.get("out") else None
    for f in out.iterdir() if out and out.is_dir() else []:
        if re.fullmatch(r"(terrio|gdal|warm)-\d+(\..*)?", f.name):
            shutil.rmtree(f) if f.is_dir() else f.unlink()


def cgroup_memory(root: Path = Path("/sys/fs/cgroup"), proc: Path = Path("/proc/self/cgroup")) -> list[str]:
    """This process's cgroup v2 memory limits: its own and those of the cgroups above it, which cap it too.

    Args:
        root: The cgroup v2 mount.
        proc: The process's cgroup file.

    Returns:
        Its `memory.max` and `memory.swap.max` (`none`: no such file), then the lowest finite
        `memory.max` of its parent cgroups (`max`: none; the root has no such file).
    """
    d = root / next(x[3:] for x in proc.read_text().splitlines() if x.startswith("0::")).lstrip("/")
    swap = d / "memory.swap.max"
    parents = [_read(str(a / "memory.max")) for a in d.parents if a.is_relative_to(root)]
    return [(d / "memory.max").read_text().strip(), swap.read_text().strip() if swap.exists() else "none",
            str(min((int(v) for v in parents if v.isdigit()), default="max"))]


def _no_active_swap() -> bool:
    """Whether the machine has no active swap (`/proc/swaps` lists none; Linux).

    Returns:
        True when no swap device or file is in use.
    """
    swaps = Path("/proc/swaps")
    return swaps.exists() and len(swaps.read_text().splitlines()) <= 1  # its header only


def run(args: argparse.Namespace) -> None:
    """Measures every case of a format and prints the report.

    Args:
        args: The parsed `run` command line.
    """
    with contextlib.ExitStack() as cleanup:
        fmt = FORMATS[args.format]
        data = args.dir
        _Handler.latency = args.latency_ms / 1000
        bandwidth = getattr(args, "bandwidth_mbps", None)
        server = ThreadingHTTPServer(("127.0.0.1", 0), lambda *a, **k: _Handler(*a, directory=str(data), **k), bind_and_activate=False)
        cleanup.callback(server.server_close)  # the socket exists from here, even if binding fails
        # Eight reading threads connect at once: with socketserver's backlog of 5, a dropped
        # connection waits a 1 s SYN retransmission, which the case would time as its read.
        server.request_queue_size = 128
        server.server_bind()
        server.server_activate()
        server.daemon_threads = True
        threading.Thread(target=server.serve_forever, daemon=True).start()
        cleanup.callback(server.shutdown)
        base = f"http://127.0.0.1:{server.server_address[1]}/"

        env = single_blas_threads(os.environ)
        env.pop("PERF_MATRIX_TERRIO_BIN", None)  # the native tool's alone
        env.update(
            RAYON_NUM_THREADS=str(args.threads),
            GDAL_NUM_THREADS=str(args.threads),
            GDAL_DISABLE_READDIR_ON_OPEN="EMPTY_DIR",
            GDAL_HTTP_MERGE_CONSECUTIVE_RANGES="YES",
            GDAL_CACHEMAX="512",
            TERRIO_CACHEMAX=str(512 << 20),  # which terrio reads first
        )
        # One remote cache budget (GDAL's `/vsicurl/` defaults to 16 MB, terrio's to 64 MiB), a
        # user's own kept: a variable the user leaves unset takes the other's value, so one set
        # budget applies to both tools (terrio falls back to GDAL's variable, as it does when reading).
        for var in ("CPL_VSIL_CURL_CACHE_SIZE", "TERRIO_HTTP_CACHE_SIZE"):
            # The results record the budget in force, in bytes: ASCII digits, as both tools parse
            # them, below 2^63 so that GDAL's signed parse takes it too.
            if (v := env.get(var)) and (not (v.isascii() and v.isdigit()) or int(v) >= 1 << 63):
                sys.exit(f"{var}={v!r}: give the remote cache budget as a whole number of bytes below 2^63")
        budget = env.get("CPL_VSIL_CURL_CACHE_SIZE") or env.get("TERRIO_HTTP_CACHE_SIZE") or str(64 << 20)
        env["CPL_VSIL_CURL_CACHE_SIZE"] = env.get("CPL_VSIL_CURL_CACHE_SIZE") or budget
        env["TERRIO_HTTP_CACHE_SIZE"] = env.get("TERRIO_HTTP_CACHE_SIZE") or env["CPL_VSIL_CURL_CACHE_SIZE"]
        # An S3 sample's environment: the server as the endpoint, none of the user's AWS settings.
        s3_env = {**S3_ENV, "AWS_S3_ENDPOINT": f"127.0.0.1:{server.server_address[1]}"}
        names = [f for f in fmt.FIXTURES if not args.only or any(o in f for o in args.only)]
        if not names:
            sys.exit("no fixtures match --only")
        samples = 1 if args.quick else args.samples
        results = args.out or data / f"results-{time.strftime('%Y%m%d-%H%M%S')}.jsonl"
        sources = args.source or getattr(fmt, "DEFAULT_SOURCES", None) or getattr(fmt, "SOURCES", ["local", "http"])
        if {"local", "cold"} & set(sources) and not PROC_IO.exists():
            sys.exit(f"local byte counts need {PROC_IO} (Linux): use --source http")
        if "cold" in sources and not hasattr(os, "posix_fadvise"):
            sys.exit("cold reads need posix_fadvise and mincore (Linux)")
        head = machine()
        tools = list(getattr(args, "tools", None) or ("terrio", "gdal"))  # `counts` runs terrio alone
        envs = {"terrio": env, "gdal": env}
        if "gdal" in tools:
            tools += getattr(fmt, "PEERS", ())  # other Python tools the format compares with
            envs |= dict.fromkeys(getattr(fmt, "PEERS", ()), env)
        if args.base:
            base_dir = args.base.expanduser().resolve()
            envs["base"] = {**env, "PYTHONPATH": os.pathsep.join(filter(None, [str(base_dir), env.get("PYTHONPATH")]))}
            tools.append("base")
            version = subprocess.run([sys.executable, "-c", "import json, terrio; print(json.dumps([terrio.__file__, terrio.__version__]))"], env=envs["base"], capture_output=True, text=True, check=True)
            module_file, module_version = json.loads(version.stdout)
            if not Path(module_file).resolve().is_relative_to(base_dir):
                sys.exit(f"--base {base_dir}: terrio is imported from {version.stdout.strip()}, not from it")
            head["machine"]["base"] = f"{module_file} {module_version}"
        if getattr(args, "rust", None):  # terrio's Rust API: the perf_matrix_reader example's program
            if not PROC_IO.exists():  # the program reads its bytes and peak memory from /proc
                sys.exit("--rust: needs /proc/self/io and /proc/self/status (Linux)")
            program = args.rust.expanduser().resolve()
            if not os.access(program, os.X_OK):
                sys.exit(f"--rust {program}: not an executable (cargo build --release -p terrio --example perf_matrix_reader)")
            envs["rust"] = {**env, "PERF_MATRIX_RUST": str(program)}
            tools.append("rust")
            head["machine"]["rust"] = str(program)
        if terrio_bin := getattr(args, "terrio_bin", None):  # terrio's command line as its binary, not `python -m terrio`
            terrio_bin = Path(terrio_bin).expanduser().resolve()
            try:
                version = subprocess.run([str(terrio_bin), "--version"], capture_output=True, text=True, check=True, timeout=60).stdout.strip()
            except (OSError, subprocess.SubprocessError) as exc:
                sys.exit(f"--terrio-bin {terrio_bin}: {exc}")
            envs["native"] = {**env, "PERF_MATRIX_TERRIO_BIN": str(terrio_bin)}
            tools.append("native")
            head["machine"]["native"] = f"{terrio_bin} {version}"
        if getattr(args, "gdal_allcpus", False):  # GDAL's second configuration: its own cache size (uncapped), every CPU
            envs["gdal_allcpus"] = {k: v for k, v in env.items() if k != "GDAL_CACHEMAX"} | {"GDAL_NUM_THREADS": "ALL_CPUS"}
            tools.append("gdal_allcpus")
            head["machine"]["gdal_allcpus"] = True
        if getattr(args, "js", None):  # the format's Node.js readers, terrio's modules from --js and --js-web
            web = args.js_web.expanduser().resolve() if getattr(args, "js_web", None) else None
            for t in (*JS_TOOLS[args.format], *(JS_WEB_TOOLS if web else ())):
                tools.append(t)
                envs[t] = {**env, "TERRIO_JS_PKG": str(args.js.expanduser().resolve()), **({"TERRIO_JS_WEB": str(web)} if web else {})}
            if not shutil.which("node"):
                sys.exit("--js needs Node.js (`node`) on PATH")
            head["machine"]["node"] = subprocess.run(["node", "--version"], capture_output=True, text=True, check=True).stdout.strip()
            modules = JS_SCRIPT.parents[1] / "node_modules"
            head["machine"]["versions"] |= {m: json.loads((modules / m / "package.json").read_text())["version"]
                                            for m in ("geotiff", "zarrita", "@zarrita/storage", "hyparquet", "hyparquet-compressors") if (modules / m).is_dir()}
            # terrio's own builds: the Node.js package's version (and the web package's, for the threads and memory64 builds)
            for label, d in (("terrio-js", args.js.expanduser()), ("terrio-js web", web)):
                if d and (d / "package.json").is_file():
                    head["machine"]["versions"][label] = json.loads((d / "package.json").read_text())["version"]
        if head["machine"]["on_ac"] is False and not args.allow_battery:
            sys.exit("on battery, timings are slower and vary: plug in, or pass --allow-battery")
        # Each worker in its own cgroup: past the cap its anonymous memory is not reclaimable (no
        # swap), so the kernel kills it; the page cache is reclaimed instead.
        cap = getattr(args, "memory_max", None)
        page = os.sysconf("SC_PAGE_SIZE")
        limit = max(page, int(cap * 2**20) // page * page) if cap else 0  # the kernel keeps whole pages
        scope = ["systemd-run", "--user", "--scope", "--quiet", "--collect", "-p", f"MemoryMax={limit}", "-p", "MemorySwapMax=0", "--"] if cap else []
        if not cap and args.format in ON_REQUEST:
            print(f"warning: {args.format} without --memory-max: the workers are not capped", file=sys.stderr, flush=True)
        if cap:
            try:  # `$` in the command line: not expanded for --scope today, which systemd plans to change
                if "--expand-environment" in subprocess.run(["systemd-run", "--help"], capture_output=True, text=True, timeout=60).stdout:
                    scope.insert(-1, "--expand-environment=no")
            except (OSError, subprocess.TimeoutExpired):
                pass  # the probe below reports it
            # The scope's own cgroup files: a manager without the memory controller starts the
            # scope but enforces nothing. A parent slice's lower memory.max would cap it too.
            try:
                p = subprocess.run([*scope, sys.executable, __file__, "_cgroup"], capture_output=True, text=True, timeout=60)
                seen, why = p.stdout.split(), f"exit {p.returncode} {p.stderr.strip()[-200:]}".strip()
            except (OSError, subprocess.TimeoutExpired) as exc:
                p, seen, why = None, [], f"{type(exc).__name__}: {exc}"
            if p is not None and p.returncode == -signal.SIGKILL:
                sys.exit(f"--memory-max {cap:g} MiB: killed before it could read its cgroup, too small for the interpreter")
            # Without the swap controller the cgroup cannot hold swap at 0: only no active swap will do.
            no_swap = _no_active_swap()
            if seen[:2] not in ([str(limit), "0"], [str(limit), "none"] if no_swap else None) or len(seen) != 3:
                sys.exit("--memory-max needs systemd-run and a user systemd manager with the memory controller (cgroup v2)"
                         f" and no swap: the worker's cgroup has memory.max and memory.swap.max {seen or 'unreadable'}, "
                         f"{'no' if no_swap else 'some'} active swap ({why})")
            if seen[2] != "max" and int(seen[2]) < limit:  # the recorded cap and cache budget would be wrong
                sys.exit(f"--memory-max {cap:g} MiB: a parent cgroup caps the workers at {int(seen[2]) / 2**20:g} MiB: choose that or less")
            # One block cache budget for every worker under the cap, --gdal-allcpus's too (a GDAL
            # configuration file could otherwise set its own): GDAL's default share of it (5%), in
            # bytes, which terrio and GDAL read alike (a plain number from 100,000 up); terrio reads
            # TERRIO_CACHEMAX (bytes) first.
            for e in envs.values():
                e["GDAL_CACHEMAX"] = e["TERRIO_CACHEMAX"] = str(max(limit // 20, 100_000))
            head["machine"]["memory_max_mb"] = limit / 2**20  # as enforced: whole pages
            remote = max(int(env["CPL_VSIL_CURL_CACHE_SIZE"]), int(env["TERRIO_HTTP_CACHE_SIZE"]))
            if {"http", "s3", "s3-public"} & set(sources) and remote + max(limit // 20, 100_000) > limit // 2:
                print(f"warning: --memory-max {cap:g} MiB: the remote cache budget ({remote / 2**20:g} MiB) is outside the"
                      " cap's block cache share; HTTP and S3 workers may be killed at the cap", file=sys.stderr)
        try:
            out_file = open(results, "x")  # one run per file: report sums every row of a file
        except FileExistsError:
            sys.exit(f"{results} exists: choose another --out")
        cleanup.callback(out_file.close)
        head["machine"]["threads"] = args.threads
        head["machine"]["remote_cache_bytes"] = {"gdal": int(env["CPL_VSIL_CURL_CACHE_SIZE"]),
                                                 "terrio": int(env["TERRIO_HTTP_CACHE_SIZE"])}
        head["machine"]["requests"] = "from_open"  # a sample's HTTP requests from its timed open on
        if not {"http", "s3"} & set(sources):
            bandwidth = None  # no HTTP or S3 read to limit: neither applied nor recorded
        cleanup.callback(setattr, _Handler, "write_root", None)
        cleanup.callback(setattr, _Handler, "rate", _Handler.rate)
        _Handler.rate = bandwidth * 1e6 / 8 if bandwidth else 0.0
        if bandwidth:
            head["machine"]["bandwidth_mbps"] = bandwidth
        out_file.write(json.dumps(head) + "\n")
        rows = []
        for case_index, (name, access, source) in enumerate(itertools.product(names, args.access or accesses(fmt), sources)):
            if source in ("http", "s3") and access in getattr(fmt, "NO_REMOTE", ()):
                print(f"{name} {access} {source}: skipped, {access} does not read over HTTP or S3", flush=True)
                continue
            if source == "s3-public" and name not in getattr(fmt, "S3_PUBLIC", {}):
                print(f"{name} {access} {source}: skipped, not in a public bucket", flush=True)
                continue
            path = data / f"{name}{fmt.EXT}"
            label = "where/sql-vs-filter" if args.format in ("geoparquet", "geopackage", "geoparquet-real") and access == "where" else access
            try:
                meta = fmt.meta(path, "threads4" if threads(access) else access)
                if source == "s3-public":  # before its samples: still the pinned object
                    check_public(fmt.S3_PUBLIC[name][0], fmt.DOWNLOADS[name][1], fmt.S3_PUBLIC[name][1])
            except Exception as exc:
                row = {"format": args.format, "fixture": name, "access": label, "source": source,
                       "meta_error": f"{type(exc).__name__}: {exc}", **fmt.axes(name)}
                rows.append(row)
                print(fmt_row(row), flush=True)
                out_file.write(json.dumps(row) + "\n")
                out_file.flush()
                continue
            if meta is None:
                continue
            if source == "s3" and getattr(fmt, "S3_WRITES", False):  # the outputs go to the server's writes bucket
                meta = {**meta, "remote": True}
                _Handler.write_root = meta["out"]
            src = {"http": base + path.name, "s3": f"s3://{BUCKET}/{path.name}"}.get(source, str(path))
            if source == "s3-public":
                src = fmt.S3_PUBLIC[name][0]
            if source == "s3":  # the fixture's listings, walked before the timed samples (a store's)
                for prefix, delimiter in itertools.product((path.name, path.name + "/"), ("", "/")):
                    _bucket_entries(os.path.abspath(data), prefix, delimiter)
            # A warm read after a cold one, or first; or after a whole-file copy and its comparison,
            # which can evict the fixture: cache it. A local copy's samples are each rewarmed below.
            output = source == "local" and access in getattr(fmt, "OUTPUT_ACCESS", ())
            if not output and (source != "cold" and "cold" in sources or source == "local" and getattr(fmt, "OUTPUT_ACCESS", ())):
                rewarm(path)
            row = {"format": args.format, "fixture": name, "access": label, "source": source, "need_bytes": meta["need_bytes"], **fmt.axes(name)}
            for k in range(samples):
                start = (case_index + k) % len(tools)
                for tool in tools[start:] + tools[:start]:  # rotate even in one-sample runs
                    if f"{tool}_error" in row:  # failed or timed out once: not again
                        continue
                    values_dir = None
                    try:
                        _settled_log()  # a killed worker's requests end before the log is cleared
                        with _lock:
                            _log.clear()
                        if output:
                            rewarm(path)  # an output's comparison may have evicted the fixture
                        spec = {"format": args.format, "tool": tool, "src": src, "access": access, "meta": meta, "cold": source == "cold"}
                        if source == "s3-public":
                            spec["local_copy"] = str(path)
                        if tool in JS_NAMES:  # Node.js's values: the runner's to remove, even after a timeout's kill
                            spec["values_dir"] = values_dir = tempfile.mkdtemp(prefix="perf-matrix-js-")
                        cmd = [*scope, sys.executable, __file__, "_worker", json.dumps(spec)]
                        if source == "s3-public":
                            tool_env = s3_public_env(envs[tool])
                        elif source == "s3":
                            tool_env = {k: v for k, v in envs[tool].items() if k not in _AWS_USER} | s3_env
                        else:
                            tool_env = envs[tool]
                        p = subprocess.run(cmd, env=tool_env, capture_output=True, text=True, timeout=args.timeout)
                        if p.returncode:
                            _clear_outputs(meta)
                        if p.returncode == -signal.SIGKILL and cap:
                            row[f"{tool}_error"] = f"SIGKILL under --memory-max {cap:g} MiB"
                            continue
                        if p.returncode:
                            err = p.stderr.strip().splitlines()
                            row[f"{tool}_error"] = err[-1][:300] if err else f"exit {p.returncode}"
                            continue
                        r = json.loads(p.stdout.strip().splitlines()[-1])
                        if r.get("resident_after"):  # still cached: not a cold read
                            _clear_outputs(meta)
                            row[f"{tool}_error"] = f"not evicted: {r['resident_after']} of {r['cache_pages']} pages stayed in the page cache"
                            continue
                        # NFS, FUSE: no block device. Any block-device read counts, so this catches
                        # a read served entirely from another cache, not one that also loaded a library.
                        if source == "cold" and not r["disk_bytes"]:
                            _clear_outputs(meta)
                            row[f"{tool}_error"] = "not cold: the read took no bytes from a block device"
                            continue
                        # this case's requests, not the warm-up's
                        log = _sample_requests(_settled_log(), r.pop("t0", -math.inf))
                        if source in ("http", "s3"):
                            r["requests"], r["rounds"] = len(log), rounds(log)
                            r["read_bytes"], r["open_bytes"] = sum(x[2] for x in log), 0  # transferred, open included
                        if "pending" in r.get("compare", {}):  # an output compared outside the worker, untimed
                            try:
                                budget = max(args.timeout, COMPARE_TIMEOUT)  # not the read's: a 2 GB comparison
                                r["compare"] = _spawned(fmt.compare_output, r["compare"]["pending"], meta, timeout=budget)
                            except SpawnTimeout:
                                _clear_outputs(meta)
                                row[f"{tool}_error"] = f"comparison: timeout: over {budget:.0f} s"
                                continue
                            except Exception as exc:
                                _clear_outputs(meta)
                                row[f"{tool}_error"] = f"comparison: {type(exc).__name__}: {exc}"
                                continue
                            r["sum"] = r["compare"]["beyond_tol"] + bool(r["compare"]["mismatch"])
                    except subprocess.TimeoutExpired:
                        _clear_outputs(meta)
                        row[f"{tool}_error"] = f"timeout: over {args.timeout:.0f} s"
                        continue
                    except (TimeoutError, ValueError, IndexError) as exc:
                        _clear_outputs(meta)
                        row[f"{tool}_error"] = f"{type(exc).__name__}: {exc}"
                        continue
                    finally:  # the sample's processes have ended: killed at a timeout, or done
                        if values_dir:
                            shutil.rmtree(values_dir, ignore_errors=True)
                    row.setdefault(tool, []).append(r)
            rows.append(summarize(row))
            print(fmt_row(rows[-1]), flush=True)
            out_file.write(json.dumps(rows[-1]) + "\n")
            out_file.flush()
        print(f"\n{results}")
        if "gdal" in tools:
            print(report([head, *rows]))


def _compare_values(c: dict) -> str:
    """A case's `values` from its worst comparison of an output with GDAL's.

    Args:
        c: The comparison.

    Returns:
        `exact`, `within_tol` or what differs.
    """
    return (
        f"DIFFER: {c['mismatch']}" if c["mismatch"]
        else f"DIFFER: {c['beyond_tol']} of {c['n']} values beyond {c['tol']:g} (max {c['max_diff']:.6g})" if c["beyond_tol"]
        else "within_tol" if c["differing"] else "exact"
    )


def _reference_compared(row: dict) -> bool:
    """Whether a case's outputs are compared with a reference GDAL wrote apart from its samples
    (`OUTPUT_ACCESS`): a tool's samples then stand without the other's.

    Args:
        row: A case's row.

    Returns:
        True for such a case.
    """
    return row.get("access") in getattr(FORMATS.get(row.get("format")), "OUTPUT_ACCESS", ())


def summarize(row: dict) -> dict:
    """A case's medians per tool, its time ratios and whether its values match GDAL's.

    A time ratio only when every sample of terrio and GDAL succeeded (a tool
    stops at its first failure), and a ratio to the base only when the base's did too: a base that
    failed where this build succeeds is listed as such. Likewise `gdal_allcpus_ratio`, the ratio to
    GDAL in its second configuration (`--gdal-allcpus`), when its samples' values equal GDAL's
    (`gdal_allcpus_values_match`, by digest, else by sum and count): a reference, it does not change
    `values`. That check covers reads only: an operation's GDAL samples carry no digest and a zero
    sum, so it compares their pixel or feature count alone; a write's count is its source's and
    always agrees. Likewise `rust_ratio`, terrio's time over the `rust` tool's (its Rust API), when
    its samples succeeded; their values are checked with GDAL's in `values`, as the base's are.
    Likewise `native_ratio`, the native binary's time (`--terrio-bin`) against GDAL's,
    when its samples succeeded and their outputs match GDAL's; a failure drops only that ratio, and
    an output that differs also labels the case DIFFER, as terrio's would.
    `values` is `exact` when every sample's
    digest equals GDAL's first, else `checksum_match` when every sample's sum and count do, else the
    first that differs.

    Args:
        row: A case's row, with the samples of each tool as lists and the errors as `*_error`.

    Returns:
        The row with each tool's medians in place of its samples, the ratios and `values`.
    """
    out = {k: v for k, v in row.items() if not isinstance(v, list)}
    tools = [t for t in ("terrio", "gdal", "base", "gdal_allcpus", "rust", "native") if t in row]
    for tool in tools:
        rs = row.get(tool)
        if not rs:
            continue
        out[tool] = {k: statistics.median(r[k] for r in rs) for k in rs[0] if k not in ("sum", "n", "compare", "digest")}
        out[tool]["total_s"] = statistics.median(r["open_s"] + r["read_s"] for r in rs)
        out[f"{tool}_sum"], out[f"{tool}_n"] = rs[0]["sum"], rs[0]["n"]
        out[f"{tool}_digest"] = rs[0].get("digest")  # `counts` compares the values read with the base's
    base_ok = "base" in out and "base_error" not in row
    if base_ok and "gdal" in out and "gdal_error" not in row:
        ref = row["gdal"][0]
        out["base_values_match"] = all(
            r["n"] == ref["n"] and math.isclose(r["sum"], ref["sum"], rel_tol=1e-6)
            for tool in ("base", "gdal") for r in row[tool]
        )
    # The base and GDAL's second configuration are optional: their failure drops only their ratio.
    if "terrio" in out and "gdal" in out and not [e for e in _errors(row) if not e.startswith(("base ", "gdal_allcpus ", "rust ", "native ", *(f"{t} " for t in OTHER_TOOLS)))]:
        out["time_ratio"] = out["terrio"]["total_s"] / out["gdal"]["total_s"]
        ref = row["gdal"][0]
        if base_ok:
            out["base_ratio"] = out["terrio"]["total_s"] / out["base"]["total_s"]
        else:
            tools = [t for t in tools if t != "base"]
        if "rust" in out and "rust_error" not in row:  # the Python module's time against the Rust API's
            out["rust_ratio"] = out["terrio"]["total_s"] / out["rust"]["total_s"]
        else:
            tools = [t for t in tools if t != "rust"]
        if "gdal_allcpus" in out and "gdal_allcpus_error" not in row:
            # Equal digests first, as for `values`: a NaN read sums to NaN, which no sum check accepts.
            out["gdal_allcpus_values_match"] = all(
                (ref.get("digest") is not None and r.get("digest") == ref["digest"])
                or (r["n"] == ref["n"] and math.isclose(r["sum"], ref["sum"], rel_tol=1e-6))
                for r in row["gdal_allcpus"]
            )
            if out["gdal_allcpus_values_match"]:
                out["gdal_allcpus_ratio"] = out["terrio"]["total_s"] / out["gdal_allcpus"]["total_s"]
        tools = [t for t in tools if t != "gdal_allcpus"]
        if "native" in out and "native_error" not in row:
            out["native_ratio"] = out["native"]["total_s"] / out["gdal"]["total_s"]
        else:
            tools = [t for t in tools if t != "native"]
        differ = next(((t, r) for t in tools for r in row[t] if r["n"] != ref["n"] or not math.isclose(r["sum"], ref["sum"], rel_tol=1e-6)), None)
        exact = ref.get("digest") is not None and all(r.get("digest") == ref["digest"] for t in tools for r in row[t])
        # Equal digests are exact first: a NaN read sums to NaN, which no sum check accepts.
        out["values"] = "exact" if exact else "checksum_match" if differ is None else f"DIFFER: {differ[0]} n {differ[1]['n']} sum {differ[1]['sum']:.6g} vs gdal n {ref['n']} sum {ref['sum']:.6g}"
        # terrio's outputs, the native binary's too, label the case; the base build's comparisons stay in its own samples
        compares = [r["compare"] for t in ("terrio", "native") if t in tools for r in row[t] if "compare" in r]
        if compares:  # outputs compared with GDAL's, pixel by pixel or feature by feature: the worst sample labels the case
            c = out["compare"] = max(compares, key=_badness)
            out["values"] = _compare_values(c)
    elif _reference_compared(row) and any("compare" in r for r in row.get("terrio", [])):
        # Compared with a reference GDAL wrote apart from its samples: valid without them, and
        # without terrio's later samples that failed.
        c = out["compare"] = max((r["compare"] for r in row["terrio"] if "compare" in r), key=_badness)
        out["values"] = _compare_values(c)
    if "time_ratio" in out:
        # A base build whose output differs from GDAL's beyond the tolerance is not ranked against.
        if any(r["compare"]["mismatch"] or r["compare"]["beyond_tol"] for r in row.get("base", []) if "compare" in r):
            out.pop("base_ratio", None)
        if any(r["compare"]["mismatch"] or r["compare"]["beyond_tol"] for r in row.get("native", []) if "compare" in r):
            out.pop("native_ratio", None)
    # The Node.js readers (`--js`) and a format's `PEERS`: each its medians, and its own ratio and
    # values check against GDAL's when every sample of both succeeded
    for t in (t for t in OTHER_TOOLS if row.get(t)):
        rs = row[t]
        out[t] = {k: statistics.median(r[k] for r in rs) for k in rs[0] if k not in ("sum", "n", "digest", "compare")}
        out[t]["total_s"] = statistics.median(r["open_s"] + r["read_s"] for r in rs)
        if f"{t}_error" in row or "gdal_error" in row or not row.get("gdal"):
            continue
        ref = row["gdal"][0]
        out[f"{t}_ratio"] = out[t]["total_s"] / out["gdal"]["total_s"]
        differ = next((r for r in rs if r["n"] != ref["n"] or not math.isclose(r["sum"], ref["sum"], rel_tol=1e-6)), None)
        out[f"{t}_values"] = ("exact" if ref.get("digest") is not None and all(r.get("digest") == ref["digest"] for r in rs)
                              else "checksum_match" if differ is None
                              else f"DIFFER: n {differ['n']} sum {differ['sum']:.6g} vs gdal n {ref['n']} sum {ref['sum']:.6g}")
        if "compare" in rs[0]:  # an output compared with GDAL's: the worst sample labels it
            out[f"{t}_values"] = _compare_values(max((r["compare"] for r in rs), key=_badness))
    return out


def _badness(c: dict) -> tuple:
    """How far an output is from GDAL's, to keep a case's worst comparison.

    Args:
        c: A comparison: `mismatch`, `beyond_tol`, `differing` and `max_diff`.

    Returns:
        A key that sorts a worse comparison higher.
    """
    return (bool(c["mismatch"]), c["beyond_tol"], c["differing"], c["max_diff"])


# The `values` of a case whose values agree with GDAL's: `exact` (the same bytes, or an output
# equal to GDAL's; features whatever their start or direction), `checksum_match` (the same count
# and sum within 1e-6; `same` in older results), or `within_tol` (an output within its tolerance
# of GDAL's).
MATCH = ("exact", "checksum_match", "same", "within_tol")


def _errors(r: dict) -> list[str]:
    """The errors recorded in a row, each prefixed by what failed.

    Args:
        r: A case's row.

    Returns:
        `"<tool> <error>"` for each `*_error` key.
    """
    return [f"{k.removesuffix('_error')} {v}" for k, v in r.items() if k.endswith("_error")]


def _counts_bytes(r: dict) -> bool:
    """Whether a row's terrio bytes are counted: not `Mcp`'s, whose commands the server reaps.

    Args:
        r: A row.

    Returns:
        False for a format with `COUNTS_BYTES = False`.
    """
    return getattr(FORMATS.get(r["format"]), "COUNTS_BYTES", True)


def _bytes(t: dict) -> int:
    """The bytes a tool read or transferred, open included.

    Args:
        t: A tool's medians in a row.

    Returns:
        The bytes.
    """
    return int(t["open_bytes"] + t["read_bytes"])


def _cold_section(ok: list[dict], run_of: dict[int, int]) -> list[str]:
    """The report's section comparing cold reads with warm local ones, when a run has both.

    Args:
        ok: The ranked cases.
        run_of: The results file of each row, by the row's `id`: a cold case pairs within its run.

    Returns:
        The section's lines, none without a pair.
    """
    by_case: dict[tuple, dict[str, dict]] = {}
    for r in ok:
        if r["source"] in ("local", "cold"):
            by_case.setdefault((r["format"], r["fixture"], r["access"], run_of.get(id(r))), {})[r["source"]] = r
    pairs = [(c["local"], c["cold"]) for c in by_case.values() if len(c) == 2]
    if not pairs:
        return []
    gm = statistics.geometric_mean
    lines = ["\n## Cold page cache (geometric means over the cases read both ways; cases in brackets)\n"]
    for fmt in sorted({warm["format"] for warm, _ in pairs}):
        ps = [(w, c) for w, c in pairs if w["format"] == fmt]
        slow = {t: gm(c[t]["total_s"] / w[t]["total_s"] for w, c in ps) for t in ("terrio", "gdal")}
        lines.append(f"{fmt} cold time / warm time: terrio x{slow['terrio']:.2f}  gdal x{slow['gdal']:.2f}  "
                     f"terrio/gdal time warm x{gm(w['time_ratio'] for w, _ in ps):.2f} cold x{gm(c['time_ratio'] for _, c in ps):.2f}  ({len(ps)})")
    return lines


def fmt_row(r: dict) -> str:
    """One line of the report for a case.

    Args:
        r: The case's summarized row.

    Returns:
        The line.
    """
    t, g = r.get("terrio"), r.get("gdal")
    s = f"{r['fixture']:34} {r['access']:9} {r['source']:5}"
    if t and "gdal" not in r and "gdal_error" not in r:  # a `counts` run: terrio's I/O only
        s += f" | KiB {_bytes(t) >> 10:7} need {r['need_bytes'] >> 10:7}" + (f" | req {t['requests']:4.0f}" if "requests" in t else "")
        if b := r.get("base"):
            s += f" | base KiB {_bytes(b) >> 10:7}" + (f" req {b['requests']:4.0f}" if "requests" in b else "")
        return s + (f" | base {r['base_error']}" if "base_error" in r else "")
    if "time_ratio" not in r:
        error = "  error: " + (" | ".join(_errors(r)) or "no sample")
        if not _reference_compared(r):
            return s + error
        done = [f"{x} {r[x]['total_s'] * 1000:.1f} ms rss {r[x]['rss_mb']:.0f} MB" for x in ("terrio", "gdal") if r.get(x) and f"{x}_error" not in r]
        return s + "".join(f" {d} |" for d in done) + (f" {r['values']} |" if "values" in r else "") + error
    s += f" {t['total_s'] * 1000:8.1f} ms vs {g['total_s'] * 1000:8.1f} x{r['time_ratio']:5.2f}"
    if _counts_bytes(r):
        s += f" | KiB {_bytes(t) >> 10:7} vs {_bytes(g) >> 10:7} need {r['need_bytes'] >> 10:7}"
    else:
        s += f" | KiB {'-':>7} vs {_bytes(g) >> 10:7} need {r['need_bytes'] >> 10:7}"
    if "requests" in t:
        s += f" | req {t['requests']:4.0f}/{g['requests']:4.0f}"
        if "rounds" in t:  # not for a public object: the tools count requests, not their timing
            s += f" rounds {t['rounds']:3.0f}/{g['rounds']:3.0f}"
    if "disk_bytes" in t:
        s += f" | disk KiB {int(t['disk_bytes']) >> 10:7} vs {int(g['disk_bytes']) >> 10:7}"
    label = r["values"] if r["values"] in MATCH else "DIFFER"
    if "out_bytes" in r.get("compare", {}):
        s += f" | out KiB {r['compare']['out_bytes'] >> 10:7} vs {r['compare']['gdal_out_bytes'] >> 10:7}"
    s += f" | init {t['init_s'] * 1000:3.0f}/{g['init_s'] * 1000:3.0f} ms rss {t['rss_mb']:4.0f}/{g['rss_mb']:4.0f} MB {label}"
    if "base_ratio" in r:
        s += f" | base {r['base']['total_s'] * 1000:8.1f} ms x{r['base_ratio']:5.2f}"
    if "rust_ratio" in r:
        u = r["rust"]
        s += (f" | rust {u['total_s'] * 1000:8.1f} ms x{r['rust_ratio']:5.2f} KiB {_bytes(u) >> 10:7}"
              + (f" req {u['requests']:4.0f}" if "requests" in u else "") + f" rss {u['rss_mb']:4.0f} MB")
    if "native_ratio" in r:
        n = r["native"]
        s += f" | native {n['total_s'] * 1000:8.1f} ms x{r['native_ratio']:5.2f} KiB {_bytes(n) >> 10:7}"
        s += (f" req {n['requests']:4.0f} rounds {n['rounds']:3.0f}" if "requests" in n else "") + f" init {n['init_s'] * 1000:3.0f} ms rss {n['rss_mb']:4.0f} MB"
    elif "native_error" in r:
        s += f" | native {r['native_error']}"
    elif "native" in r:  # no ratio: its output differs from GDAL's, the case's DIFFER
        s += " | native output differs"
    if "gdal_allcpus_ratio" in r:
        s += f" | gdal ALL_CPUS {r['gdal_allcpus']['total_s'] * 1000:8.1f} ms x{r['gdal_allcpus_ratio']:5.2f}"
    elif "gdal_allcpus_error" in r or r.get("gdal_allcpus_values_match") is False:
        s += f" | gdal ALL_CPUS {r.get('gdal_allcpus_error') or 'values differ from the first configuration'}"
    for x in (x for x in OTHER_TOOLS if f"{x}_ratio" in r):
        s += (f" | {x} {r[x]['total_s'] * 1000:8.1f} ms x{r[f'{x}_ratio']:5.2f} KiB {_bytes(r[x]) >> 10:7}"
              + (f" req {r[x]['requests']:4.0f} rounds {r[x]['rounds']:3.0f}" if "requests" in r[x] else "")
              + f" rss {r[x]['rss_mb']:4.0f} MB {r[f'{x}_values'].split(':')[0]}")
    return s


def _gdal_allcpus_section(ok: list[dict], computed: list[dict]) -> list[str]:
    """The report's section on GDAL's second configuration: both ratios side by side.

    Args:
        ok: The ranked cases, for the ratios.
        computed: Every case with a time ratio, ranked or not, for the second configuration's
            failures: a case whose terrio values differ from GDAL's lists its failure here too.

    Returns:
        The section's lines.
    """
    both = [r for r in ok if "gdal_allcpus_ratio" in r]
    lines = ["\n## GDAL with its default GDAL_CACHEMAX (under --memory-max, the capped budget) and GDAL_NUM_THREADS=ALL_CPUS (geometric means of terrio time / GDAL time, "
             "GDAL's first configuration, then this one; cases in brackets)\n"]
    if both:
        gm = statistics.geometric_mean
        lines.append(f"all     x{gm(r['time_ratio'] for r in both):.2f} / x{gm(r['gdal_allcpus_ratio'] for r in both):.2f}({len(both)})")
        for axis in ("source", "access"):
            groups: dict[str, list[dict]] = {}
            for r in both:
                groups.setdefault(r[axis], []).append(r)
            lines.append(f"{axis:7} " + "  ".join(
                f"{k} x{gm(r['time_ratio'] for r in rs):.2f} / x{gm(r['gdal_allcpus_ratio'] for r in rs):.2f}({len(rs)})" for k, rs in sorted(groups.items())))
    flips = sorted((r for r in both if (r["time_ratio"] < 1) != (r["gdal_allcpus_ratio"] < 1)), key=lambda r: -r["gdal_allcpus_ratio"])
    lines.append(f"terrio faster than GDAL in one configuration only: {len(flips)}")
    lines += ["  " + fmt_row(r) for r in flips[:20]]
    failed = [r for r in computed if "gdal_allcpus_error" in r or r.get("gdal_allcpus_values_match") is False]
    lines.append(f"GDAL failed or read other values in this configuration only (no second ratio): {len(failed)}")
    lines += ["  " + fmt_row(r) for r in failed]
    return lines


def _python_valid(r: dict) -> bool:
    """Whether a summarized row's terrio (Python) samples are complete and its values match GDAL's.

    Args:
        r: A summarized row.

    Returns:
        True when every terrio and GDAL sample succeeded (the row has a time ratio) and terrio's
        values match GDAL's: a case whose terrio samples failed, even some of them, is not
        compared. A base build that differs does not exclude terrio: `summarize` names the first
        tool that differs, terrio before base, so a `DIFFER: base` label means terrio matched.
    """
    values = str(r.get("values"))
    return "time_ratio" in r and "terrio_error" not in r and (values in MATCH or values.startswith("DIFFER: base "))


def _js_section(rows: list[dict]) -> list[str]:
    """The report's section on the Node.js readers (`--js`), if any ran.

    Args:
        rows: Summarized rows.

    Returns:
        The section's lines: per reader, the geometric means of its time / GDAL's and / terrio's
        (Python) over the cases whose values match GDAL's, by source; then its value mismatches and
        failures, one line per distinct error with the cases it ended.
    """
    gm = statistics.geometric_mean
    lines = []
    for t in (t for t in JS_NAMES if any(t in r or f"{t}_error" in r for r in rows)):
        # Every case whose values match GDAL's has a GDAL ratio; the ratio to terrio's Python time
        # only those whose Python samples all succeeded and matched GDAL's too.
        ok = [r for r in rows if r.get(f"{t}_values") in MATCH and f"{t}_ratio" in r]

        def cell(rs, t=t):
            py = [r for r in rs if _python_valid(r)]
            vs_py = f"x{gm(r[t]['total_s'] / r['terrio']['total_s'] for r in py):.2f}" if py else "-"
            return f"x{gm(r[f'{t}_ratio'] for r in rs):.2f} ({len(rs)}) / {vs_py} ({len(py)})"

        by_source = "".join(f"  {src} {cell(rs)}" for src in JS_SOURCES if (rs := [r for r in ok if r["source"] == src]))
        lines.append(f"{t:10} {cell(ok)}{by_source}" if ok else f"{t:10} no case with values matching GDAL's")
        differ = [r for r in rows if f"{t}_values" in r and r[f"{t}_values"] not in MATCH]
        lines.append(f"{t} values differ from GDAL's: {len(differ)}" + "".join(
            f"\n  {r['fixture']}/{r['access']}/{r['source']}: {r[f'{t}_values']}" for r in differ))
        errors: dict[str, list[str]] = {}
        for r in (r for r in rows if f"{t}_error" in r):
            errors.setdefault(r[f"{t}_error"], []).append(f"{r['fixture']}/{r['access']}/{r['source']}")
        lines.append(f"{t} failed: {sum(map(len, errors.values()))}" + "".join(
            f"\n  {e} ({len(cases)}): {', '.join(cases[:5])}{' ...' if len(cases) > 5 else ''}" for e, cases in errors.items()))
    if lines:
        lines.insert(0, "\n## JavaScript in Node.js (time / GDAL time and / terrio's Python time; geometric means over the cases "
                        "whose values match GDAL's, and for terrio's Python time those whose Python samples all succeeded "
                        "and match GDAL's too; cases in brackets)\n")
    return lines


def _rust_section(ok: list[dict], rows: list[dict]) -> list[str]:
    """The report's section on the `rust` tool: terrio's Python module against its Rust API.

    Args:
        ok: The ranked cases, for the ratios.
        rows: Every case, for the Rust API's failures.

    Returns:
        The section's lines.
    """
    both = [r for r in ok if "rust_ratio" in r]
    gm = statistics.geometric_mean
    lines = ["\n## terrio's Python module against its Rust API (geometric means of terrio time / Rust time, >1: the Python module "
             "is slower; cases in brackets)\n"]
    if both:
        lines.append(f"all     x{gm(r['rust_ratio'] for r in both):.2f}({len(both)})")
        for axis in ("source", "access"):
            groups: dict[str, list[float]] = {}
            for r in both:
                groups.setdefault(r[axis], []).append(r["rust_ratio"])
            lines.append(f"{axis:7} " + "  ".join(f"{k} x{gm(v):.2f}({len(v)})" for k, v in sorted(groups.items())))
        slow = sorted((r for r in both if r["rust_ratio"] >= 1.1), key=lambda r: -r["rust_ratio"])
        lines.append(f"the Python module slower by 10% or more: {len(slow)}")
        lines += ["  " + fmt_row(r) for r in slow[:20]]
        # Remote reads in one thread transfer the same bytes in the same requests from run to run:
        # a difference is another call path, not the binding's cost.
        exact = [r for r in both if r["source"] in ("http", "s3") and not threads(r["access"])]
        io = [r for r in exact if (_bytes(r["rust"]), r["rust"]["requests"]) != (_bytes(r["terrio"]), r["terrio"]["requests"])]
        lines.append(f"other bytes or requests than the Python module (remote, one thread): {len(io)}/{len(exact)}")
        lines += ["  " + fmt_row(r) for r in io]
    failed = [r for r in rows if "rust_error" in r]
    lines.append(f"the Rust API failed: {len(failed)}")
    lines += [f"  {r['fixture']} {r['access']} {r['source']}: {r['rust_error']}" for r in failed]
    return lines


def _peer_section(rows: list[dict]) -> list[str]:
    """The report's section on the formats with `PEERS`: terrio against the best tool of each case.

    Args:
        rows: Summarized rows.

    Returns:
        The section's lines: per case, terrio's time and peak memory against the lowest of the
        other tools' (`gdal` included), leaving out a tool that failed or whose values differ.
    """
    lines = []
    for r in rows:
        peers = getattr(FORMATS.get(r.get("format")), "PEERS", ())
        others = {"gdal": r["gdal"]} if peers and r.get("gdal") and "gdal_error" not in r else {}
        others |= {t: r[t] for t in peers if r.get(f"{t}_values") in MATCH}
        lines += [f"  {r['fixture']}/{r['access']}: {t} {r.get(f'{t}_error') or r.get(f'{t}_values') or 'not run'}" for t in peers if others and t not in others]
        if not others or not _python_valid(r):  # terrio failed, or its values differ: listed with the failures
            continue
        cells = []
        for key, unit, scale in (("total_s", "ms", 1000), ("rss_mb", "MB", 1)):
            best = min(others, key=lambda t: others[t][key])
            cells.append(f"{r['terrio'][key] * scale:.0f} {unit} vs {best} {others[best][key] * scale:.0f} x{r['terrio'][key] / others[best][key]:.2f}")
        lines.append(f"{r['fixture']}/{r['access']}: " + ", ".join(cells))
    return ["\n## terrio against the best other tool of each case (time, peak memory; >1: terrio is behind)\n", *lines] if lines else []


def report(rows: list[dict]) -> str:
    """The report of a run: rankings, geometric means by axis, I/O and failures.

    Only cases whose values equal GDAL's are ranked; mismatches and failures are listed apart.

    Args:
        rows: Summarized rows, and the machine line of each results file.

    Returns:
        The report's text.
    """
    heads = [r["machine"] for r in rows if "machine" in r]
    # The results file of each row (its machine line comes first), so thread counts pair within a run.
    run_of, run = {}, 0
    for r in rows:
        run += "machine" in r
        run_of[id(r)] = run
    rows = [r for r in rows if "machine" not in r]
    lines = []
    for h in heads:
        lines.append(f"machine: {h['cpu']}, {h['cpus']} CPUs (quota {h['cpu_quota']}), {h['mem_gb']} GB, {h['os']}, AC {h['on_ac']}, load {h['load']:.1f}, {h['versions']}"
                     + (f", HTTP link {h['bandwidth_mbps']:g} Mbit/s" if h.get("bandwidth_mbps") else "")
                     + (f", workers capped at {h['memory_max_mb']:g} MiB" if h.get("memory_max_mb") else ""))
    if len({(h["cpu"], h["cpus"], h["cpu_quota"], h["mem_gb"]) for h in heads}) > 1:
        lines.append("WARNING: these results come from different machines: compare ratios within one machine only")
    # Only files with remote rows count requests; none: the fixture's path only, before the S3 source
    remote_runs = {run_of[id(r)] for r in rows if r.get("source") in ("http", "s3")}
    if len({h.get("requests") for i, h in enumerate(heads, 1) if i in remote_runs}) > 1:
        lines.append("WARNING: these results count HTTP requests by different rules: compare request counts within one rule only")
    if len({h.get("bandwidth_mbps") for i, h in enumerate(heads, 1) if i in remote_runs}) > 1:
        lines.append("WARNING: these results mix HTTP links of different --bandwidth-mbps, and the HTTP geometric means mix them: compare HTTP ratios within one link only")
    if len({h.get("memory_max_mb") for h in heads}) > 1:
        lines.append("WARNING: these results mix workers capped at different --memory-max (or none): compare within one cap only")
    # Every remote read uses the budget, public S3's too (which the server counts no requests of)
    cached_runs = {run_of[id(r)] for r in rows if r.get("source") in ("http", "s3", "s3-public")}
    if len({json.dumps(h.get("remote_cache_bytes"), sort_keys=True) for i, h in enumerate(heads, 1) if i in cached_runs}) > 1:
        lines.append("WARNING: these results mix remote cache budgets: compare HTTP bytes and requests within one budget only")
    pools = {h.get("threads") for h in heads}
    if len(pools) > 1:
        lines.append(f"WARNING: these results mix --threads {sorted(pools, key=str)}: the thread scaling is left out")
    computed = [r for r in rows if "time_ratio" in r]
    ok = [r for r in computed if r["values"] in MATCH]
    # and the reference-compared cases with one tool's samples only (`_reference_compared`)
    differ = [r for r in computed if r["values"] not in MATCH] + [
        r for r in rows if "time_ratio" not in r and _reference_compared(r) and r.get("values", "exact") not in MATCH]
    inexact = [r for r in ok if r["values"] not in ("exact", "within_tol")]
    based = [r for r in ok if "base_ratio" in r]
    if based:
        gm = math.exp(statistics.fmean(math.log(r["base_ratio"]) for r in based))
        lines.append(f"\n## This build against the base (terrio time / base time; geometric mean x{gm:.3f}, {len(based)} cases)\n")
        for title, rs in (
            ("slower by 10% or more", sorted((r for r in based if r["base_ratio"] >= 1.1), key=lambda r: -r["base_ratio"])),
            ("faster by 10% or more", sorted((r for r in based if r["base_ratio"] <= 1 / 1.1), key=lambda r: r["base_ratio"])),
        ):
            lines.append(f"{title}: {len(rs)}")
            lines += ["  " + fmt_row(r) for r in rs[:20]]
    if any("base_error" in r or "base" in r for r in rows):
        fixed = [r for r in ok if "base_error" in r]
        broken = [r for r in rows if "terrio_error" in r and r.get("base_values_match") is True]
        lines.append(f"the base failed, this build succeeds: {len(fixed)}")
        lines += [f"  {fmt_row(r)} | base {r['base_error']}" for r in fixed]
        lines.append(f"this build fails, the base succeeded: {len(broken)}")
        lines += ["  " + fmt_row(r) for r in broken]
    if any(h.get("gdal_allcpus") for h in heads) or any("gdal_allcpus_error" in r for r in rows):
        lines += _gdal_allcpus_section(ok, computed)
    lines += _js_section(rows)
    lines += _peer_section(rows)
    if any("rust" in r or "rust_error" in r for r in rows):
        lines += _rust_section(ok, rows)
    lines.append("\n## Worst cases (terrio time / GDAL time)\n")
    lines += [fmt_row(r) for r in sorted(ok, key=lambda r: -r["time_ratio"])[:20]]
    lines.append("\n## Geometric mean of the time ratios by axis (>1: terrio slower; cases in brackets)\n")
    for axis in ("format", "access", "source", "codec", "dtype", "layout"):
        groups: dict[str, list[float]] = {}
        for r in ok:
            groups.setdefault(r[axis], []).append(r["time_ratio"])
        cells = sorted(((math.exp(statistics.fmean(map(math.log, v))), k, len(v)) for k, v in groups.items()), reverse=True)
        lines.append(f"{axis:7} " + "  ".join(f"{k} x{gm:.2f}({n})" for gm, k, n in cells))
    by_case: dict[tuple, dict[int, dict]] = {}
    for r in ok:
        if threads(r["access"]):
            by_case.setdefault((r["format"], r["fixture"], r["source"], run_of.get(id(r))), {})[threads(r["access"])] = r
    scaling = []
    for fmt, source in sorted({(f, s) for f, _, s, _ in by_case}):
        for n in sorted({n for c in by_case.values() for n in c if n > 1}):
            pairs = [(c[1], c[n]) for (f, _, s, _), c in by_case.items() if (f, s) == (fmt, source) and 1 in c and n in c]
            if pairs:
                speedup = {t: math.exp(statistics.fmean(math.log(one[t]["total_s"] / r[t]["total_s"]) for one, r in pairs)) for t in ("terrio", "gdal")}
                ratio = math.exp(statistics.fmean(math.log(r["time_ratio"]) for _, r in pairs))
                scaling.append(f"{fmt} {source:5} threads{n:<2} terrio x{speedup['terrio']:.2f}  gdal x{speedup['gdal']:.2f}  terrio/gdal time x{ratio:.2f}  ({len(pairs)})")
    if scaling and len(pools) <= 1:
        lines.append("\n## Thread scaling (time with 1 reading thread / time with N; geometric means, cases in brackets)\n")
        lines += scaling
    lines += _cold_section(ok, run_of)
    counted = [r for r in ok if _counts_bytes(r)]
    more_bytes = [r for r in counted if _bytes(r["terrio"]) > 1.25 * _bytes(r["gdal"]) + 65536]
    over_need = [r for r in counted if _bytes(r["terrio"]) > 1.5 * r["need_bytes"] + 262144]
    lines.append("\n## I/O\n")
    for source in ("http", "s3"):  # each source's own: S3 adds listings and drops size requests
        remote = [r for r in ok if r["source"] == source]
        if remote:
            more_rounds = [r for r in remote if r["terrio"]["rounds"] > r["gdal"]["rounds"]]
            lines.append(f"more request rounds than GDAL ({source}): {len(more_rounds)}/{len(remote)}")
            lines += ["  " + fmt_row(r) for r in more_rounds]
    lines.append(f"more bytes than GDAL (>1.25x + 64 KiB): {len(more_bytes)}/{len(counted)}")
    lines += ["  " + fmt_row(r) for r in more_bytes]
    lines.append(f"more than 1.5x the bytes needed (+ 256 KiB): {len(over_need)}/{len(counted)}")
    lines += ["  " + fmt_row(r) for r in over_need]
    errors = [r for r in rows if "time_ratio" not in r]
    within = [r for r in ok if r["values"] == "within_tol"]
    if within:
        lines.append(f"\noutputs within tolerance of GDAL's (ranked): {len(within)}" + "".join(
            f"\n  {r['fixture']}/{r['access']}: {c['differing']} of {c['n']} values differ, max {c['max_diff']:.6g} <= {c['tol']:g}"
            for r in within for c in [r["compare"]]))
    lines.append(f"\nvalues not byte-identical to GDAL's (sum within 1e-6 and count equal; ranked): {len(inexact)}")
    lines += ["  " + fmt_row(r) for r in inexact]
    lines.append(f"\nvalues differ from GDAL (not ranked): {len(differ)}" + "".join(
        f"\n  {r['fixture']}/{r['access']}/{r['source']} " + (f"x{r['time_ratio']:.2f}" if "time_ratio" in r else "(no time ratio)") + f": {r['values']}"
        for r in differ))
    lines.append(f"errors: {len(errors)}" + "".join("\n  " + fmt_row(r) for r in errors))
    return "\n".join(lines)


# `counts`: representative reads over HTTP, whose bytes transferred and requests repeated exactly
# from run to run (measured on one machine), so a pull request's compare with its base's exactly:
# (format, fixture, accesses). Local reads are left out: their `rchar` also counts other files
# (procfs) and varied by up to 8 KiB between runs; so are threaded reads, whose bytes vary with
# which thread fetches a shared block first.
COUNT_CASES = [
    ("geotiff", "u16_zstd_p2", ["window", "windows16", "full", "overview"]),
    ("zarr", "v3_zstd_c512", ["window", "windows16", "full"]),
    ("zarr", "v3_shard2048_c256", ["window", "windows16", "full"]),
    ("geoparquet", "poly_wkb_rg64k_zstd_bbox_sorted", ["bbox", "full"]),
    ("flatgeobuf", "poly_index", ["bbox", "bbox16", "full"]),
    ("geopackage", "poly_rtree_sorted", ["bbox", "full"]),
    ("shapefile", "poly_qix", ["bbox", "bbox16", "full"]),  # full downloads the files whole
    ("shapefile", "poly_noindex", ["bbox"]),  # without a .qix, the files are downloaded whole
]


def counts(args: argparse.Namespace) -> list[dict]:
    """Reads `COUNT_CASES` with terrio alone, one sample each, and with `args.base` too if given.

    Args:
        args: The parsed `counts` command line.

    Returns:
        The cases' summarized rows.
    """
    rows = []
    for k, (fmt, fixture, access) in enumerate(COUNT_CASES):
        out = args.out / f"{k:02}-{fmt}-{fixture}.jsonl"
        with contextlib.redirect_stdout(sys.stderr):  # standard output is the counts table alone
            run(argparse.Namespace(
                format=fmt, dir=args.dir / getattr(FORMATS[fmt], "DIR", fmt), only=[fixture], access=access, source=["http"],
                # One thread in terrio's pools. Its HTTP reads still send up to PARALLEL_RUNS range
                # requests at once (http.rs), but each fetch plans its requests before sending, so
                # bytes and requests stay exact; only their rounds vary.
                threads=1, latency_ms=20, samples=1, quick=True, timeout=args.timeout, out=out, base=args.base,
                allow_battery=True, tools=["terrio"]))
        new = [json.loads(line) for line in out.read_text().splitlines()[1:]]
        # A read the fixture does not have (`meta` None) writes no row: list it as not compared
        ran = {r["access"] for r in new}
        new += [{"format": fmt, "fixture": fixture, "access": a, "source": "http", "meta_error": "not run: no such read of the fixture"}
                for a in access if a not in ran]
        rows += new
    return rows


def counts_report(rows: list[dict]) -> str:
    """The I/O counts of `counts` rows, and the cases whose counts or values differ from the base's.

    Bytes are those the server sent, open included, and requests the HTTP requests: both repeat
    exactly from run to run. Request rounds are left out: they vary with how concurrent requests
    overlap in time. A case is marked DIFFERS when its bytes or requests differ from the base's,
    VALUES DIFFER when the values read do (their count, sum, NaN equal to NaN, or digest), and not
    compared when either build failed, with the error listed.

    Args:
        rows: Summarized rows of a `counts` run.

    Returns:
        Plain text in aligned columns: the workflow posts it in a code block.
    """
    with_base = any("base" in r or "base_error" in r for r in rows)
    table, differ, errors, compared = [], [], [], 0
    cell = lambda x: "" if x is None else f"{int(x):,}"  # noqa: E731
    for r in rows:
        case = f"{r['format']} {r['fixture']} {r['access']} {r['source']}"
        t, b = r.get("terrio"), r.get("base")
        marks = []
        if not t or (with_base and not b):
            errors.append(f"{case}: {' | '.join(_errors(r)) or 'no sample'}")
            marks.append("not compared")
        elif b:
            compared += 1
            if (_bytes(t), t.get("requests")) != (_bytes(b), b.get("requests")):
                marks.append("DIFFERS")
            sums = (r["terrio_sum"], r["base_sum"])
            digests = (r.get("terrio_digest"), r.get("base_digest"))
            if (r["terrio_n"] != r["base_n"] or (sums[0] != sums[1] and not all(map(math.isnan, sums)))
                    or (None not in digests and digests[0] != digests[1])):
                marks.append("VALUES DIFFER")
            if marks:
                differ.append(case)
        mine = (_bytes(t), t.get("requests")) if t else (None, None)
        theirs = (_bytes(b), b.get("requests")) if b else (None, None)
        table.append((case, *map(cell, mine + theirs), " ".join(marks)))
    width = max([len("case")] + [len(row[0]) for row in table])
    lines = [f"{'case':{width}} {'bytes':>13} {'requests':>8} {'base bytes':>13} {'base req':>8}"]
    lines += [f"{c:{width}} {b1:>13} {q1:>8} {b2:>13} {q2:>8}  {m}".rstrip() for c, b1, q1, b2, q2, m in table]
    if with_base:
        head = f"{len(differ)} of {compared} cases differ from the base (bytes, requests or values)"
    else:
        head = f"{len(rows) - len(errors)} cases"
    head += f"; {len(errors)} failed, not compared" if errors else ""
    return "\n".join([head, ""] + lines + ([""] + [f"error: {e}" for e in errors] if errors else []))


def main() -> None:
    """Runs the command line: `fixtures`, `run`, `counts`, `touched`, `report` or a worker."""
    if len(sys.argv) > 2 and sys.argv[1] == "_worker":
        print(json.dumps(worker(json.loads(sys.argv[2]))))
        return
    if sys.argv[1:] == ["_cgroup"]:  # run's --memory-max probe, in the workers' scope
        print(*cgroup_memory())
        return
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = p.add_subparsers(dest="cmd", required=True)
    for name in ("fixtures", "run"):
        s = sub.add_parser(name, allow_abbrev=False)
        s.add_argument("--format", choices=list(FORMATS), default="geotiff")
        s.add_argument("--dir", type=Path, default=Path("~/.cache/terrio-bench/matrix"), help="fixtures in DIR/FORMAT")
    r = sub.choices["run"]
    r.add_argument("--only", nargs="*", help="fixture name substrings")
    r.add_argument("--access", nargs="*", help="access patterns (default: all of the format's)")
    r.add_argument("--source", nargs="*", choices=["local", "http", "cold", "s3", "s3-public"],
                   help="local (from the page cache after the first read), http, cold: the local file dropped from the page cache before each sample (Linux), "
                        "s3: the HTTP source as an S3 bucket, or s3-public: the fixtures' objects in public AWS buckets, unsigned (geotiff-real, geoparquet-real)")
    r.add_argument("--threads", type=int, default=4, help="RAYON_NUM_THREADS and GDAL_NUM_THREADS, for every access (GDAL's second configuration takes ALL_CPUS)")
    r.add_argument("--latency-ms", type=float, default=20, help="simulated round-trip time of the HTTP source")
    r.add_argument("--bandwidth-mbps", type=float,
                   help="limit the HTTP and S3 sources to this many megabits per second, shared by all connections (default: unlimited)")
    r.add_argument("--memory-max", type=float, help="run each worker in a cgroup capped at this many MiB, without swap (Linux, systemd-run --user)")
    r.add_argument("--samples", type=int, default=3, help="samples per tool, in alternating order; the median")
    r.add_argument("--quick", action="store_true", help="one sample per tool")
    r.add_argument("--timeout", type=float, default=120, help="seconds a read may take before it is reported as a timeout")
    r.add_argument("--out", type=Path, help="results JSONL, a new file (default: DIR/FORMAT/results-<time>.jsonl)")
    r.add_argument("--base", type=Path, help="another terrio build to time too: a directory with its terrio package")
    r.add_argument("--terrio-bin", type=Path, help="cli and cli-vector: also time terrio's command-line binary at this path (cargo build --release -p terrio-cli), as the tool `native`")
    r.add_argument("--gdal-allcpus", action="store_true",
                   help="also time GDAL with its default GDAL_CACHEMAX (under --memory-max, the capped budget) and GDAL_NUM_THREADS=ALL_CPUS, "
                        "a second reference configuration")
    r.add_argument("--js", type=Path, nargs="?", const=JS_SCRIPT.parents[1] / "pkg-node", metavar="PKG",
                   help=f"also time the format's Node.js readers ({', '.join(f'{f}: {a}, {b} and {c}' for f, (a, b, c) in JS_TOOLS.items())}), "
                        "terrio's modules built for Node.js in PKG (default js/pkg-node: the full module's terrio.js, cog/, zarr/, geoparquet/), "
                        "the libraries in js/node_modules; the local, cold, http and s3 sources (an S3 source as the server's unsigned path-style URL)")
    r.add_argument("--js-web", type=Path, nargs="?", const=JS_SCRIPT.parents[1] / "pkg", metavar="PKG",
                   help="with --js: also time the full module's threaded and memory64 builds (terrio_js_threads, terrio_js_memory64), "
                        "loaded through `load` from the package `node js/build.mjs` builds in PKG (default js/pkg); memory64 needs Node.js 24 or later")
    r.add_argument("--rust", type=Path, help="also time terrio's Rust API, without Python: the program "
                   "`cargo build --release -p terrio --example perf_matrix_reader` builds (target/release/examples/perf_matrix_reader); "
                   + ", ".join(RUST_FORMATS) + " only")
    r.add_argument("--allow-battery", action="store_true", help="run on battery power (timings slower and noisier)")
    c = sub.add_parser("counts", allow_abbrev=False, help="I/O counts of a few representative cases, terrio alone, against --base")
    c.add_argument("--dir", type=Path, default=Path("~/.cache/terrio-bench/matrix"), help="fixtures in DIR/FORMAT, made by `fixtures`")
    c.add_argument("--out", type=Path, required=True, help="a new directory for the results files")
    c.add_argument("--base", type=Path, help="another terrio build: a directory with its terrio package")
    c.add_argument("--timeout", type=float, default=300, help="seconds a read may take")
    sub.add_parser("touched", help="the formats whose files the paths on standard input change, one a line")
    rep = sub.add_parser("report")
    rep.add_argument("results", type=Path, nargs="+", help="results files, one or several formats")
    a = p.parse_args()
    if a.cmd == "run":
        for name in ("samples", "threads", "timeout", "bandwidth_mbps", "memory_max"):
            value = getattr(a, name)
            if value is not None and (not math.isfinite(value) or value <= 0):
                p.error(f"--{name.replace('_', '-')} must be positive and finite")
        if a.js_web and not a.js:
            p.error("--js-web: also give --js")
        if a.js and a.format not in JS_TOOLS:
            p.error(f"--js: the Node.js readers read {', '.join(JS_TOOLS)}")
        if a.memory_max is not None and getattr(FORMATS[a.format], "COMPARES_OUTPUT", False):
            # their workers compare the output with GDAL's, which the cap would count as terrio's
            p.error(f"--memory-max: {a.format} compares its outputs in the capped worker; read and large formats only")
        if a.rust and a.format not in RUST_FORMATS:
            p.error(f"--rust: {a.format} is not read by the Rust API's program: {', '.join(RUST_FORMATS)} only")
        if a.rust and a.memory_max is not None:  # the worker holds a copy of the values the capped program sends it
            p.error("--rust: not with --memory-max, which would count the worker's copy of the values as the program's")
        if a.terrio_bin and FORMATS[a.format] not in (Cli, CliVector):  # whose terrio commands `Cli.command` runs
            p.error(f"--terrio-bin: {a.format} does not run terrio's commands: cli and cli-vector only")
    if a.cmd == "touched":
        print(" ".join(touched([line.strip() for line in sys.stdin if line.strip()])))
        return
    if a.cmd == "counts":
        if not math.isfinite(a.timeout) or a.timeout <= 0:
            p.error("--timeout must be positive and finite")
        a.dir, a.out = a.dir.expanduser().resolve(), a.out.expanduser().resolve()
        if a.out.exists():  # new: `run` refuses to overwrite a results file
            p.error(f"--out {a.out} exists: choose another --out")
        a.out.mkdir(parents=True)
        rows = counts(a)
        print(counts_report(rows))
        if not any(r.get("terrio") and (r.get("base") or not a.base) for r in rows):
            sys.exit(1)  # nothing was compared: no green run on nothing
        return
    if a.cmd == "report":
        print(report([json.loads(line) for f in a.results for line in f.read_text().splitlines() if line.strip()]))
        return
    if a.cmd == "run" and a.access and (bad := set(a.access) - set(accesses(FORMATS[a.format]))):
        p.error(f"--access {' '.join(sorted(bad))}: {a.format} reads are {' '.join(accesses(FORMATS[a.format]))}")
    sources = getattr(FORMATS[a.format], "SOURCES", ["local", "http", "cold", "s3"])  # cold and s3 on request only
    sources = sources + (["s3-public"] if hasattr(FORMATS[a.format], "S3_PUBLIC") else [])  # on request only
    if a.cmd == "run" and a.source and (bad := set(a.source) - set(sources)):
        p.error(f"--source {' '.join(sorted(bad))}: {a.format} runs from {' '.join(sources)}")
    # absolute: the readers take a relative path as a URL
    a.dir = a.dir.expanduser().resolve() / getattr(FORMATS[a.format], "DIR", a.format)
    a.dir.mkdir(parents=True, exist_ok=True)
    if a.cmd == "fixtures":
        FORMATS[a.format].make(a.dir)
    else:
        run(a)


if __name__ == "__main__":
    main()
