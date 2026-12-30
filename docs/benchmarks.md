# Benchmarks

The [benchmark dashboard](bench/index.html) tracks terrio on `main`. Use it to see when
a change affected a particular operation. The [daily checks](#benchmark-history-on-main)
count CPU instructions, estimate cycles and measure peak heap use. The dashboard also
shows elapsed times against GDAL for selected operations. Those timings can vary on shared
runners, so they don't trigger regression alerts.

The comparisons below time complete terrio and GDAL commands on the same data,
including startup, reads and writes. Each tool gets its own CPU tuning. We publish a ratio
only when the run passes the [output checks](#correctness-gates) and the background load check.

## Timings on real data

On a 14,412 × 14,412 mosaic, we tested both tools at 1, 2, 4, 8, 16 and 32 logical CPUs.
GDAL was fastest at 16 and terrio at 32, so the comparison uses each tool's fastest
measured configuration. At those settings, terrio ran hillshade 4.77× and slope 3.31×
as fast as `gdaldem`.
On one CPU, `gdaldem` ran those tasks 1.56× and 1.68× as fast as terrio
([5 November](#terrain-rows-5-november-2026)).

The [24 October run](#rerun-on-24-october-2026) compared each tool at its best tested
CPU budget. Eight of 22 cases passed all checks, with terrio running 1.21× to 1.65×
as fast as GDAL. In a [separate test at one or two CPUs](benchmark-253-current.md),
each tool was faster in four of eight cases. These timings apply to the machines
and datasets listed with each run.

## Method

- Each tool is tuned independently at CPU budgets of 1, 2, 4, 8, 16, and the available maximum.
  Every setting receives a warm-up and three timed samples. Each tool selects its own lowest
  median, then receives an independent warm-up and fresh measurement samples. These are the best
  observed settings among the tested budgets, not a claim of globally optimal configuration.
- Measurement runs alternate Terrio/GDAL and GDAL/Terrio order. Tables show the median and full
  minimum–maximum range of seven samples, or five for large files. Raw samples and tuning results
  accompany the tables in JSON. Ratios describe observed medians, not statistical significance.
  The Checks column marks a **wide timing range** when either tool's maximum sample exceeds twice
  its median; this annotation does not alter the samples or their median ratio.
- On Linux, `taskset` restricts each process and all its child threads to its selected CPU budget.
  `RAYON_NUM_THREADS`, `GDAL_NUM_THREADS`, and `gdalwarp`'s `NUM_THREADS` also configure the pools.
  A budget of one therefore bounds Terrio's workers outside Rayon as well. On other platforms,
  these variables are hints; the script does not claim a hard CPU limit.
  The Linux runner uses the lowest-numbered available CPU IDs for both tools.
  Budgets count logical CPUs; the selection does not distinguish physical cores from SMT siblings.
  Hardware topology and OS placement can
  therefore affect these machine-specific results. Budgets above the available affinity are rejected.
- The Linux runner estimates competing CPU use from machine CPU time minus the measured child's
  CPU time. Estimates are averaged by elapsed time across each paired tuning or measurement
  series, reducing clock-tick noise in short commands. If a series exceeds one CPU, the row
  receives no ratio. The check is intentionally machine-wide: work outside the pinned CPU set can
  still contend for shared caches, memory bandwidth and package power. Raw background estimates
  are retained. This detects contention; it does not
  provide hardware isolation or remove filesystem and network noise. On other platforms,
  background CPU use is unmeasured and ratios carry no background-load guarantee.
- Every invocation starts with an empty, separate output directory. PAM statistics caches are
  disabled. Validation runs after timing, against the final output of each selected setting.
  The benchmark does not prove that every earlier invocation produced the same output.
- GDAL uses its single-process `gdal raster mosaic` and `gdal raster polygonize` commands.
  Mosaic resolution is explicitly averaged, as in the former `gdalbuildvrt` command, to accept
  tiles whose resolutions differ at floating-point precision. Both COG writers build fresh average
  overviews; GDAL is explicitly told to ignore source overviews. Warp benchmarks retain NAD83 (`EPSG:4269` → `EPSG:26913`) to avoid measuring different
  datum transformations or grid availability. Networking for datum grids is disabled.
- GDAL Shapefile output explicitly uses UTF-8 encoding to match Terrio. The countries GeoJSON
  fixture has scalar attributes supported by Shapefile.
- Memory ratios are omitted: launching commands from a Python process that also validates large
  datasets can contaminate child peak-RSS accounting with inherited parent memory.

## Correctness gates

A zero exit status is insufficient. Failed commands, validation errors, differing outputs, and
excessive background CPU use are visible in the table and receive **no speed ratio**.

Raster outputs are read through GDAL and compared at every base and overview pixel, including
validity masks, data types, nodata, scale/offset, units, color interpretation and color tables.
CRSs must be semantically equal; affine transforms use absolute tolerance `1e-8` and relative
tolerance `1e-12`. Pixels are compared exactly (with NaNs equal). Approximate pixel agreement
is deliberately not scored as equivalence; a rounding difference may therefore exclude an
otherwise useful result. Metadata outside these checks, compression ratios, and physical file
layouts are not asserted to be identical.

Vector outputs compare field names/types, CRS, and every feature's attribute values and normalized
geometry WKB. Disk-sorted hashes allow different feature order without keeping whole datasets in
memory. Generated feature IDs and layer names are ignored. Coordinates are compared exactly after
normalizing ring starts, orientations and multipart order. Topologically equal geometries with
different vertices can consequently be excluded. The check is conservative rather than a test of
all possible notions of vector equivalence.

Summary cases check the captured JSON against the source. Statistics from **both** commands are
checked against an independent NumPy reduction of valid source pixels, using relative tolerance
`1e-6` and absolute tolerance `1e-8`. This matters for GDAL 3.13.3: the SRTM case returned incorrect
statistics in our check at eight threads (it matched NumPy with one), even though `gdalinfo`
exited successfully, so that row has no speed ratio. The
[original measurements](https://github.com/opengeos/terrio/blob/66cd00e8b2ff9b8c68decbc2f07ca5af072e2d09/docs/benchmark-parity.md#gdal-multithreaded-statistics)
include the thread counts and GDAL versions tested.

## Rerun on 24 October 2026

The rerun covers all 19 small-file/remote cases plus the large-mosaic window, hillshade and slope
cases. The other historical large-file timings remain withdrawn. The full case list is still
available in the script.

22 distinct cases were measured; 13 passed the output checks and 8 also passed the background-load
gate. Other computation jobs were temporarily paused for these measurements. Any rows still marked
**background load** are diagnostic timings, not supported performance comparisons.

Hardware: Intel Xeon w7-3445, 40 available logical CPUs, Linux. GDAL 3.13.3; Terrio 0.5.0, optimized
release build. All runs tested CPU budgets 1, 2, 4, 8, 16 and 40, with three tuning samples per
budget. Small-file measurements use seven fresh samples and large-file measurements use five. Times
below are median [min–max].

[Raw tuning and measurement samples, commands, background CPU estimates and complete validation
details](benchmark-results.json) are retained for every row. The nearest warp was repeated after an
earlier load rejection; the table uses the latest run for that task and retains both runs in JSON.
Machine-specific paths are replaced with documented placeholders. A dash means the row was excluded
from speed comparisons.


### Summaries

| Task | terrio median [range] | GDAL median [range] | CPUs T / G | terrio vs GDAL | Checks |
|---|---|---|---|---|---|
| Raster info: USGS 3DEP tile (3612×3612) | 14 ms [13 ms–15 ms] | 55 ms [53 ms–57 ms] | 1 / 1 | — | background load |
| Raster statistics: SRTM 90 m (4269×2465) | 105 ms [99 ms–108 ms] | 47 ms [44 ms–51 ms] | 8 / 8 | — | GDAL statistics differ from NumPy |
| Vector info: US counties GeoPackage | 18 ms [14 ms–20 ms] | 28 ms [26 ms–30 ms] | 4 / 1 | 1.56× faster | pass |

### Raster conversion

| Task | terrio median [range] | GDAL median [range] | CPUs T / G | terrio vs GDAL | Checks |
|---|---|---|---|---|---|
| GeoTIFF → COG (Deflate): USGS 3DEP tile | 195 ms [189 ms–200 ms] | 296 ms [286 ms–309 ms] | 40 / 40 | — | pixels differ (exact check) |
| GeoTIFF → GeoTIFF (LZW, tiled): Landsat (4 bands) | 56 ms [55 ms–59 ms] | 80 ms [77 ms–84 ms] | 40 / 16 | — | background load |
| GeoTIFF → Zarr: SRTM 90 m | 64 ms [61 ms–66 ms] | 51 ms [50 ms–55 ms] | 16 / 8 | — | band 1: color interpretation differs |

### Raster operations

| Task | terrio median [range] | GDAL median [range] | CPUs T / G | terrio vs GDAL | Checks |
|---|---|---|---|---|---|
| Translate: window + Int16: USGS 3DEP tile | 46 ms [44 ms–49 ms] | 56 ms [54 ms–57 ms] | 40 / 40 | 1.21× faster | pass |
| Warp to NAD83 / UTM 13N, nearest: USGS 3DEP tile | 155 ms [149 ms–589 ms] | 229 ms [214 ms–482 ms] | 40 / 8 | 1.48× faster | pass; wide timing range |
| Warp to NAD83 / UTM 13N, bilinear: USGS 3DEP tile | 197 ms [194 ms–202 ms] | 261 ms [257 ms–271 ms] | 40 / 8 | — | pixels differ (exact check); background load |
| Mosaic 4 USGS 3DEP tiles → GeoTIFF | 373 ms [285 ms–769 ms] | 541 ms [513 ms–1.02 s] | 40 / 8 | 1.45× faster | pass; wide timing range |
| Mosaic 4 USGS 3DEP tiles → VRT | 14 ms [13 ms–14 ms] | 33 ms [31 ms–33 ms] | 1 / 1 | — | band 1: color interpretation differs; background load |

### Vector conversion

| Task | terrio median [range] | GDAL median [range] | CPUs T / G | terrio vs GDAL | Checks |
|---|---|---|---|---|---|
| Shapefile → GeoPackage: 7,342 populated places | 57 ms [54 ms–61 ms] | 80 ms [74 ms–82 ms] | 8 / 1 | — | field names/types differ |
| GeoPackage → FlatGeobuf: US counties | 51 ms [49 ms–56 ms] | 64 ms [62 ms–67 ms] | 4 / 8 | — | background load |
| GeoPackage → GeoParquet: US counties | 70 ms [68 ms–76 ms] | 104 ms [100 ms–107 ms] | 4 / 1 | 1.48× faster | pass |
| GeoJSON → Shapefile: world countries (176 features) | 31 ms [27 ms–33 ms] | 49 ms [47 ms–51 ms] | 8 / 1 | 1.60× faster | pass |
| Filter + reproject: US counties → EPSG:5070 | 45 ms [42 ms–48 ms] | 50 ms [47 ms–52 ms] | 4 / 1 | — | features differ (exact check); background load |

### Raster ↔ vector

| Task | terrio median [range] | GDAL median [range] | CPUs T / G | terrio vs GDAL | Checks |
|---|---|---|---|---|---|
| Rasterize US counties at 0.01° | 137 ms [133 ms–160 ms] | 317 ms [315 ms–327 ms] | 40 / 4 | — | background load |
| Polygonize NLCD land cover (966×731) | 585 ms [582 ms–618 ms] | 432 ms [413 ms–442 ms] | 16 / 16 | — | background load |

### Remote data

| Task | terrio median [range] | GDAL median [range] | CPUs T / G | terrio vs GDAL | Checks |
|---|---|---|---|---|---|
| Info of a remote COG (USGS 3DEP on S3) | 471 ms [334 ms–540 ms] | 623 ms [619 ms–636 ms] | 1 / 1 | 1.32× faster | pass |

### Large rasters

| Task | terrio median [range] | GDAL median [range] | CPUs T / G | terrio vs GDAL | Checks |
|---|---|---|---|---|---|
| Window 2048² of the mosaic | 38 ms [38 ms–39 ms] | 62 ms [56 ms–67 ms] | 16 / 16 | 1.65× faster | pass |
| Hillshade of the mosaic | 498 ms [495 ms–511 ms] | 3.96 s [3.91 s–4.03 s] | 40 / 4 | — | pixels differ (exact check) |
| Slope of the mosaic | 788 ms [718 ms–1.61 s] | 4.67 s [4.61 s–4.84 s] | 40 / 4 | — | pixels differ (exact check); wide timing range |

## Terrain rows, 5 November 2026

The hillshade and slope cases of the large mosaic, rerun when `terrio dem` began computing its
products a row at a time: the previous build (main at `696709c`) and the new one, each measured
against GDAL by the harness above on the same machine, at the best CPU budgets (1 to 32) and at
one CPU (`--thread-counts 1`). The `--kernel-version 3.13` arithmetic that matches GDAL 3.13.3
supports only these two products; the others are not compared with GDAL here.

Hardware: Intel Core i9-14900K, 32 available logical CPUs, Linux. GDAL 3.13.3; Terrio 0.7.0,
optimized release builds. Large-file measurements use five samples; times are median [min–max].
All rows pass output validation and the background-load gate. A first run of the previous build
failed that gate and is excluded; it is kept with the others in the
[raw samples](benchmark-results-2026-11-05.json), where each run's `terrio_commit` names the build
it measured: `696709c` for the previous build, `885b5a2` for this one. These timings come from a
different machine than the 24 October rerun, so the two tables are not comparable with each other.

| Task | CPUs | previous build | this build | GDAL | terrio vs GDAL |
|---|---|---|---|---|---|
| Hillshade of the mosaic | best (32 / 16) | 684 ms [672 ms–708 ms] | 566 ms [554 ms–637 ms] | 2.70 s [2.69 s–2.74 s] | 4.77× faster |
| Slope of the mosaic | best (32 / 16) | 1.08 s [1.07 s–1.09 s] | 1.06 s [1.06 s–1.08 s] | 3.51 s [3.49 s–3.53 s] | 3.31× faster |
| Hillshade of the mosaic | 1 | 5.77 s [5.73 s–5.79 s] | 4.97 s [4.93 s–5.02 s] | 3.19 s [3.17 s–3.20 s] | 1.56× slower |
| Slope of the mosaic | 1 | 7.22 s [7.16 s–7.24 s] | 6.73 s [6.72 s–6.75 s] | 4.01 s [4.00 s–4.02 s] | 1.68× slower |

The GDAL column and ratio are from the runs of this build; GDAL's medians in the previous build's
runs are within 0.5% of these. On one CPU most of Terrio's time is reading the 14412 × 14412
Deflate mosaic: `terrio info --stats` of it alone takes about 4.1 s there, against 4.0 s for the
whole of `gdaldem slope`. With all CPUs, slope is bound by that reading and the writing, so its
faster rows barely show.

## Output checks (#253)

The 24 October rows that failed the exact output checks were investigated in
[#253](https://github.com/opengeos/terrio/issues/253); [Benchmark Parity](benchmark-parity.md)
records what differed and how it was fixed. The issue closed on 2 November 2026.
The [recheck that day](benchmark-253-current.md) at `328c3cc2` passed output validation
on all eight original public-fixture cases against GDAL 3.13.3.
It includes fresh timing samples and independent tuning at CPU budgets one and
two; all eight rows pass the unchanged background-load gate. Separate checks at
one, two, four and twelve CPUs match both GDAL and each tool's single-thread
outputs. Full-image diagnostics and raw commands/samples are retained with the report.

The [earlier rerun](benchmark-253-rerun.md), its six-pass result, and the 24 October
tables are earlier snapshots. Their samples are preserved rather than
combined with the November measurements. The five cases reported by Bitruvius
could not be reproduced with the original inputs and commands, which were unavailable.

## History

The previous tables have been withdrawn following [#246](https://github.com/opengeos/terrio/issues/246).
They used a GDAL thread setting known to be slower for some tasks, did not validate outputs before
scoring them, and included runs made while other work was using the machine. Those speed-up ratios
are not supported as comparisons of equivalent work at each tool's best observed settings.

The tables on this page replace them, with the method above.

## Running the benchmarks

Use the latest GDAL release and matching Python bindings. The commands below pin the version
used for this update; check GDAL's download page before a future rerun.

Linux CPU affinity requires `taskset` from util-linux. Vector validation requires an external
`sort` supporting `-S 64M` and `-T DIR`, as provided by GNU coreutils or compatible BSD versions.
`gsort` is preferred when available (for example, GNU coreutils installed on macOS). Missing or
incompatible sort commands are reported as validation failures and receive no ratio. Windows
users need these Unix tools through WSL or another compatible environment.
Vector geometry normalization also requires GDAL built with GEOS. Missing GEOS or a failed
normalization produces a validation failure and receives no ratio.

```sh
conda create -n terrio-benchmark -c conda-forge gdal=3.13.3 libgdal-arrow-parquet=3.13.3 libgdal-grib=3.13.3 libgdal-jp2openjpeg=3.13.3 libgdal-netcdf=3.13.3 libgdal-hdf5=3.13.3 numpy
conda activate terrio-benchmark
export PROJ_DATA="$CONDA_PREFIX/share/proj"
scripts/fetch_test_data.sh ../terrio-data
scripts/fetch_large_data.sh ../terrio-large-data
CARGO_BUILD_JOBS=2 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 cargo build --release -p terrio-cli

# Keep large temporary outputs on disk, and stop competing workloads before timing.
mkdir -p ../terrio-benchmark-scratch
TMPDIR="$PWD/../terrio-benchmark-scratch" python scripts/benchmark.py ../terrio-data \
  --large ../terrio-large-data --remote --out benchmarks.md
```

`--threads N` sets the **maximum** candidate CPU budget, rather than claiming that both tools
use exactly N threads. `--thread-counts 1,4,16` supplies an explicit candidate set. `--runs`,
`--large-runs`, and `--tune-runs` control the respective sample counts; all must be positive.
`--only hillshade` selects a description substring for a focused rerun. `--max-background-cpus`
controls the competing-load threshold; increasing it weakens that protection and is recorded in
JSON. `--out FILE` writes Markdown and `FILE.json`, checkpointing completed rows. The recorded
`source_commit` identifies the harness checkout; the selected `TERRIO_BIN` and its reported version
are recorded separately.

`--modis DIR` times the HDF4 driver on MODIS land products (one granule each of MOD13A1 and MYD09Q1, two
of MYD11A2), downloaded from NASA; it needs `libgdal-hdf4`. A subsampled GeoTIFF or window
that lacks GDAL's band unit passes with a note, since GDAL drops the unit there. Its bilinear warp
of a 4800 x 4800 tile is reported as differing, without a ratio: the tile is slanted in EPSG:4326 and
reduced more than twofold along y, where GDAL sizes the kernel by the chunk and terrio's default by
the pixel, so that its result does not depend on the memory.

The regression tests cover wrong-but-successful commands, independent tuning, alternating order,
fresh outputs, inherited CPU affinity, noisy measurements, pixel/mask/metadata differences,
vector feature differences, and a deliberately corrupted GDAL statistics summary:

```sh
python -m unittest discover -s scripts/tests -v
```

## Benchmark history on main

The timings above are snapshots on one machine. To follow main over time, the daily `bench` run
counts the CPU instructions, estimated cycles and peak heap of the instruction-count benchmarks
(`crates/terrio/benches/instructions.rs` and the commands of `crates/terrio-cli/benches/cases.txt`)
under Valgrind, and keeps every run on the `bench-data` branch. The [benchmark history
dashboard](bench/index.html) shows them as a list of the benchmarks that moved, worst first, a
heatmap of each run's steps, or one chart of all of them, filtered by regressions, improvements,
release, area or name. Counts repeat between runs, where timings on shared runners vary by 10–30%,
so a step of 2% in instructions, or 5% in estimated cycles or peak heap, is worth checking; a step
between two environments (another Rust release, Valgrind, or CPU feature set) is shown as such, and
reported only when it is large. Each regression of main adds a line to check per benchmark to one open
`perf-regression` issue, and running `bench` by hand with `ref` set to an older commit of main
narrows its range there. See [Testing: benchmark history on
main](testing.md#benchmark-history-on-main) for what is recorded and how runs are compared. Counts
are not time: confirm a step with a timing on real data, as above.

## Performance matrix

`scripts/perf_matrix.py` looks for slow cases across a whole format in one run, rather than
one file at a time. Each format lists the ways its files vary and the ways they are read:

| Format | Files vary by | Reads |
|---|---|---|
| GeoTIFF | codec and predictor, data type, tiled or stripped, band or pixel interleave, 1–12 bands | one window, 16 windows, whole file, 8x decimated (overview), 1, 2, 4 and 8 threads sharing 16 windows |
| Zarr | v2 or v3, codec (zlib, gzip, zstd, Blosc LZ4/Zstd with shuffle or bitshuffle, none), data type, chunk size, sharding, cube chunking | one window, 16 windows, whole array, one band of a cube, 1, 2, 4 and 8 threads sharing 16 windows |
| GeoParquet | geometry type, WKB or GeoArrow, compression, row group size, covering bbox column, spatial sort | all columns, two columns, a bbox of 1% of the extent, 16 bboxes, 1, 2, 4 and 8 threads sharing 16 bboxes, an attribute filter |
| FlatGeobuf | geometry type, with or without a spatial index | all columns, two columns, a bbox of 1% of the extent, 16 bboxes |
| GeoPackage (vector) | geometry type, R-tree or none, rows in Hilbert order or not, 400,000 or 2,000,000 rows | as GeoParquet's |
| Shapefile | geometry type, `.qix` spatial index or none, encoding (a UTF-8, LATIN1, CP1251 or CP932 `.cpg`, or a GBK language driver id and no `.cpg`) | all columns, two columns, a bbox of 1% of the extent, 16 bboxes, 1, 2, 4 and 8 threads sharing 16 bboxes |
| GeoJSON, GeoJSONSeq, CSV | geometry type (100,000 polygons or lines, 500,000 points; CSV geometry as WKT) | all columns streamed (`open_stream`), two columns, all columns read eagerly (`open_vector`) |
| GeoPackage tiles, PNG, WebP (`geopackage-tiles`) | one 4096 x 4096 RGB image: GeoPackage tiles (PNG, JPEG or WebP, 256 x 256, five zoom levels), a PNG file, a lossless or lossy WebP file | as GeoTIFF's; 8x decimated for the GeoPackages only |
| Warped VRT (`warped-vrt`) | one 14400 x 7200 RGB uint8 LZW GeoTIFF, each band in its own plane, in one-row strips, 128-row strips or 256 x 256 tiles; a bilinear mosaic VRT of it, warped to EPSG:3857 in a VRT | 8 rows of 12 tiles of 235 x 235 pixels, through one handle or by 1, 2, 4 and 8 threads each with its own handle |
| xarray reprojection (`xarray-reproject`) | one float32 DEM of 4096 x 4096 pixels, mirrored to 8192 x 8192, as a NumPy or a dask array | the whole array (NumPy); the whole dask array, or 512 x 512 pixels of the result |
| Time cube (`stac-cube`) | 6 dates of two 2048 x 2048 uint16 bands and a class band at half their resolution, one COG each, 512 x 512 tiles | mean NDVI of 256 zones at each date, mean of a band over the dates (also on a grid of the next UTM zone, and of two images per day), 16 windows one after another |
| GRIB | GRIB2 data representation (simple, complex, complex with second-order spatial differencing, IEEE, PNG, JPEG 2000), 3 or 12 messages of 2048 x 2048 float32 values packed at GDAL's bit width (11 to 16 bits; IEEE float32), read as float64 | as GeoTIFF's, with one message (`band`) in place of an overview |
| netCDF, HDF5 (`netcdf`, `hdf5`) | classic or netCDF-4 file; contiguous, or chunks of 512 or 256 pixels, of one row, or of 512 pixels spanning the three time steps; DEFLATE with shuffle or none; float32 or int16. `hdf5`: three of the netCDF-4 files named `.h5` | of variable `b` (three 2048 x 2048 time steps as bands): as GeoTIFF's, with one time step (`band`) in place of an overview |
| JPEG 2000 | reversible 5/3 (lossless) or irreversible 9/7 (`QUALITY=25`), tiles of 512 or 1024 pixels or one tile, 6, 3 or 1 resolution levels, 1 or 3 bands, uint16 or uint8 | as GeoTIFF's; the 8x decimated read decodes a resolution level |
| GeoTIFF writes (`geotiff-write`) | codec and predictor (none, DEFLATE, LZW and ZSTD with predictor 2 or 3, RGB and YCbCr JPEG), data type, tile size, band or pixel interleave, 1–12 bands | a COG with average overviews, a COG without overviews, a tiled GeoTIFF, the COG with one thread |
| Zarr writes (`zarr-write`) | codec (none, ZLIB, GZIP, ZSTD, Blosc with lz4 or zstd and byte or bit shuffle, LZ4), data type, 1 or 12 bands, chunk size (256 or 512) | Zarr v2, Zarr v3, v2 with one thread |
| Zarr conversions (`zarr-convert`) | data type, the source's chunk size (512 or 2048), both to chunks of 512 | output uncompressed, ZSTD |
| GeoParquet writes (`geoparquet-write`) | geometry type (400,000 polygons or lines, 2,000,000 points) | WKB, a covering bbox column, Snappy, row groups of 65,536 rows |
| FlatGeobuf and GeoPackage writes (`flatgeobuf-write`, `geopackage-write`) | geometry type, as GeoParquet writes | with a spatial index (FlatGeobuf's packed R-tree, GeoPackage's R-tree) |
| GeoTIFF, real data (`geotiff-real`) | public files: a Sentinel-2 band with nodata, a sparse COG and a COG with a mask band made from it, a big-endian DEM in strips | as GeoTIFF's, and every band's mask |
| GeoParquet, real data (`geoparquet-real`) | one public file: 737,334 building footprints | as GeoParquet's, on the file's own extent and columns |
| OpenStreetMap PBF (`osm`) | two public extracts: Liechtenstein (3 MB) and Luxembourg (46 MB) | each of the five layers of GDAL's OSM driver whole, two columns of `lines`, `multipolygons` read eagerly |
| GeoTIFF larger than a worker's memory (`geotiff-large`) | `u16_deflate_p2`'s terrain tiled 8 × 8: a 32768 × 32768 UInt16 COG (BigTIFF), 2 GiB of pixels, 2.1 GB | as GeoTIFF's, without the whole raster, and a whole-file copy (`translate`), with `--memory-max` |
| Zarr larger than a worker's memory (`zarr-large`) | `v3_zstd_u16`'s terrain tiled 8 × 8: a 32768 × 32768 UInt16 Zarr v3 array, Zstandard, in chunks of 512 pixels, and in shards of 4096 holding them; 2 GiB of pixels, 1.7 GB each | as Zarr's, without the whole array or a band, and `geotiff-large`'s whole-file copy (`translate`), with `--memory-max` |
| GeoParquet larger than a worker's memory (`geoparquet-large`) | `poly_wkb_rg64k_zstd_bbox_sorted`'s 400,000 polygons tiled 6 × 6 over 6 × 6 of its extents: 14,400,000 polygons, 1.9 GB | as GeoParquet's bboxes, threads and `where`, returning about as many rows: bboxes of GeoParquet's size (1/60 of the side), `id < 111`; with `--memory-max` |

GDAL or zarr-python writes one fixture per file combination. terrio and GDAL each read every
fixture in every way, from a local path and over HTTP from a local server that adds a 20 ms
round-trip time. Every read runs in a fresh process, in alternating order, three times; the
median is reported. A process's first open and read pay one-time costs (library loading, thread
pools); they are measured on a tiny file before the case and reported apart as `init`.

Every case records:

- time (open plus read), against GDAL's;
- bytes read (local: `rchar` of `/proc/self/io`) or transferred (HTTP), against GDAL's and against
  the bytes the read needs: the compressed chunks, tiles or row groups' columns it touches, read
  from the file's own chunk tables;
- HTTP requests and sequential rounds of requests: a request that starts after every request in
  flight has ended waited for them, so it opens a new round. A sample counts every request it
  started from its timed open on, the fixture's or not (GDAL 3.13.3's Zarr asks for
  `<dimension>/zarr.json` beside a v3 store), and none for the warm-up's file. Results from before
  `--source s3` counted only requests for the fixture's own paths: in a quick run, GDAL 3.13.3's
  HTTP reads of a Zarr v3 store and a GeoPackage now count 2 more requests each. The results' first
  line records the rule, and the report warns when combined files with HTTP rows count by different
  rules;
- peak memory, and whether terrio's values equal GDAL's, in every sample of both tools. Time and
  peak memory are taken before this check.

The values check hashes the values a read returned, not its metadata (a CRS or a geometry type
returned beside a table is not compared). A raster read hashes as its data type and its
bytes in C order (a band read as `(1, h, w)` or `(h, w)` hashes the same); a table hashes each
column by name, cast to a canonical type (64-bit integers and floats, large strings and binaries,
top-level extension columns as their storage) and serialized as Arrow IPC, so row order, every attribute and
the geometry's bytes count. A case whose hashes equal GDAL's in every sample is `exact`. Otherwise
the check falls back to the sum and count of the pixels, or of the rows' `id` (`value` when `id`
is not read): counts equal and sums within relative tolerance `1e-6` give `checksum_match`, which is
still ranked but listed apart as not byte-identical. Anything else is a mismatch. A geometry that
one tool returns as WKB and the other as native GeoArrow (a bbox read of a GeoArrow file: terrio
native, GDAL WKB) hashes differently, so these cases are `checksum_match` at best.
Process peak RSS includes initialization, warm-up and retained read results, but excludes
subsequent validation allocations. On Linux it is the worker's own, `VmHWM` of
`/proc/self/status`: `ru_maxrss` carries the parent's memory over fork and exec, so it would
include the runner's. Without `VmHWM` it is `ru_maxrss`, its units normalized for Linux and macOS.

Only cases where every sample of both tools succeeded and matched GDAL's values (`exact` or
`checksum_match`) are ranked; the report lists failures, timeouts and value mismatches apart. Local byte counts need Linux's
`/proc/self/io`. Local reads after the first come from the OS page cache, so the matrix measures
decoding and I/O logic, not the disk.

Writes time the write call alone. Each tool loads a lossless GeoTIFF fixture into memory first
(terrio's `open_raster`, a GDAL `MEM` copy), writes a 256 × 256 crop of it with the case's options
as its warm-up, then writes the whole raster to a new file on local disk: terrio with
`terrio.write_raster`, GDAL with `gdal.Translate` and the `COG` or `GTiff` driver. Both get the
same creation options, spelled out (compression, predictor, block size, interleave, photometric,
`OVERVIEW_RESAMPLING=AVERAGE` and `OVERVIEWS=IGNORE_EXISTING` or `NONE`); GDAL also gets
`NUM_THREADS` from `--threads`. ZSTD is written at level 1 (`ZSTD_LEVEL`, `LEVEL` for GDAL's COG
driver): this build of terrio writes the levels above 4 at level 4. At level 1 the UInt16 files
match GDAL's in size, while terrio's Float32 predictor-3 files are about 3% larger. GDAL's COG driver takes no `PHOTOMETRIC`: it writes 3-band JPEG
as YCbCr itself, so RGB JPEG is measured as a tiled GeoTIFF only. The `cog_threads1` pattern sets
`RAYON_NUM_THREADS` and `GDAL_NUM_THREADS` to 1. `init` then includes loading the source.

A write is checked against GDAL's output, not by a checksum. GDAL writes a reference output once
per case, untimed; after each terrio sample GDAL reads terrio's output and the reference and
compares their grid, overview sizes, geotransform (absolute tolerance `1e-8`, relative `1e-12`),
CRS, band types, color interpretations, mask flags and nodata, then every pixel of every band and
overview level, NaNs equal. The case is `exact` when nothing differs, `within_tol` when only
pixels differ and none by more than the case's tolerance, and `DIFFER` otherwise; the worst
sample decides. The tolerance is 0 except for JPEG: 24, the largest difference measured between
the two writers' RGB JPEG of the fixture, where 1.3% of the values differ and both outputs have
the same mean error against the source. The row keeps the comparison (values compared, differing,
beyond the tolerance, largest and summed difference) and the two output sizes, shown as `out
KiB`. For writes, the bytes columns are the bytes each process read during the write (GDAL's COG
driver reads back its temporary overview file), and `need` is the source's uncompressed size.
Each output is deleted after its sample, and the run's output directory when it ends.

`--source s3` on `geotiff-write` or `zarr-write` sends each output to the harness's S3 server
instead of a local file: `s3://` through terrio, `/vsis3/` through GDAL (with
`CPL_VSIL_USE_TEMP_FILE_FOR_RANDOM_WRITE=YES`, which a GeoTIFF or COG needs), path-style, plain HTTP, dummy keys, the
round-trip time of `--latency-ms`. The server takes PUT, multipart uploads and DELETE, stores each
object whole as a file, and logs every request: the row's `req` and `rounds` are the requests from
the timed write on, and the byte columns the bytes of their bodies, for the two tools. Time and
peak memory are the write call's, as for a local write. The comparison with GDAL's reference reads the
object as the server stored it. It is not run by default (`--source local` is), and `--bandwidth-mbps` limits
uploads as it limits reads. Not measured: GeoParquet (after its direct upload to a store merges),
Azure, and a real store.

Zarr writes load a GeoTIFF fixture as GeoTIFF writes do and write it with
`terrio.write_raster(driver="Zarr", compress=..., options={"FORMAT": ...})` and GDAL's Zarr driver
(`FORMAT`, `COMPRESS`), each in 256 x 256 chunks, their default; outputs are compared the same way,
and so are the codecs of the raster array (names, levels and chunk shape), which equal pixels do not show.
Output sizes are the whole stores', X and Y coordinate arrays and metadata included (GDAL's
12-band store also holds a PAM sidecar).
terrio writes ZSTD at level 1, so GDAL is given `ZSTD_LEVEL=1` (its default is 13); ZLIB and GZIP
are level 6 in both, and ZLIB and LZ4 are Zarr v2 only in both. The Blosc cases (`BLOSC_CNAME`,
`BLOSC_SHUFFLE`), LZ4 and a 512 x 512 `BLOCKSIZE` are given to both writers as GDAL's creation
options, and the chunk shape and Blosc parameters are compared with the codecs. Sharding is not
measured: GDAL 3.13.3 has no creation option to write it. terrio's Blosc chunks are written by its
own encoders: they decode as GDAL's, with sizes within about 10% of GDAL's.
GDAL's Zarr writer runs on one thread whatever `GDAL_NUM_THREADS` is, so `v2_threads1` also
compares terrio on one thread. GDAL 3.13.3 keeps a multi-band array's CRS in a PAM sidecar it does
not read back: the 12-band reference is compared through a VRT carrying the source's CRS. In Zarr
v3, GDAL writes an integer array without nodata with `"fill_value": null`, which the specification
does not allow, where terrio writes 0, which GDAL reads as nodata: the integer v3 cases are
`DIFFER` by their mask flags and nodata, with every pixel compared all the same (both write NaN
for floats).

Zarr conversions go from a store on disk to another, `terrio.convert` against `gdal.Translate`, and
are compared as the writes are. The sources are 16384 x 4096 pixels, wide enough that the rows
converted at a time are fewer than a chunk of 2048 pixels holds: a converter that decodes such a
chunk again for each of them shows it in its time.

GeoParquet writes load a GeoParquet fixture (terrio's `open_vector`, a GDAL `MEM` copy) and write
it with `terrio.write_vector` and with `gdal.VectorTranslate` to the Parquet driver. terrio's
GeoParquet writer takes no options, so GDAL is given its layout: `GEOMETRY_ENCODING=WKB`,
`WRITE_COVERING_BBOX=YES`, `COMPRESSION=SNAPPY`, `ROW_GROUP_SIZE=65536` and `SORT_BY_BBOX=NO`.
GeoArrow, other compressions, row group sizes and sorting are therefore not measured. terrio's
output is compared with GDAL's reference as the benchmark compares vectors (field names and
types, CRS, every feature's attributes and normalized geometry, in any order), then by row and
row group counts, columns, compression, geometry encoding and covering. An output whose bytes
were already compared in the case is not compared again. The comparison runs in the sample's
process, within `--timeout`: comparing the 2,000,000 points takes about a minute on a desktop.
For this reason `/perf-matrix` with no format leaves `geoparquet-write` out: request it by name,
with a longer timeout (`/perf-matrix geoparquet-write --timeout 600`).

FlatGeobuf and GeoPackage writes start from the same sources and are timed and compared the same
way, with `driver="FlatGeobuf"` or `"GPKG"` and GDAL's FlatGeobuf or GPKG driver. terrio's
writers take no options and write a spatial index, so GDAL is given `SPATIAL_INDEX=YES` (and, for
GeoPackage, `GEOMETRY_NAME=geom`, terrio's column name). The FlatGeobuf writers order features
along the index, so the features are compared in any order, then whether both outputs have a
spatial index and the same geometry column name. A GeoPackage records its write time
(`gpkg_contents.last_change`), so no two outputs have the same bytes and each sample's output is
compared.
Like `geoparquet-write`, `/perf-matrix` with no format leaves them out: request them by name,
with the same longer timeout for the 2,000,000 points (`/perf-matrix geopackage-write --timeout 600`).

The GeoParquet `where` request is reported separately as `where/sql-vs-filter`: Terrio uses
`terrio.sql`, while GDAL uses `pyogrio.read_arrow(where=...)`. This compares complete filtering
workflows, including their different execution paths. Unsupported HTTP SQL inputs appear as
errors and are excluded from rankings. On the GeoArrow fixtures, whose coordinates are separate
x and y columns, GDAL's optimized attribute filter returns no rows when no spatial filter is set:
it tests each row group's x and y statistics against an empty envelope and skips every group
(GDAL 3.13.3, [`ogrparquetlayer.cpp`](https://github.com/OSGeo/gdal/blob/25b8361d578c4e362d07206df84b783ca076ab60/ogr/ogrsf_frmts/parquet/ogrparquetlayer.cpp#L2024-L2130)).
GDAL therefore reads any fixture with separated coordinates (here these two) with
`OGR_PARQUET_OPTIMIZED_ATTRIBUTE_FILTER=NO`, set only for the read. It then returns the 4,000
matching rows and reads 48.8 and 47.4 MiB where the read needs 48.8 and 47.3 MiB. The `id`
statistics prune no row group of these spatially sorted files: on the WKB fixtures sorted the
same way GDAL's generic filter took 408 and 195 ms against
420 and 185 ms for its optimized one (points, polygons; provisional), and about 5 times as long
on the unsorted fixture, whose groups the statistics prune (175 against 33 ms). terrio's SQL returns their
geometry as WKB and GDAL as native GeoArrow, so these cases are `checksum_match` at best.

FlatGeobuf reads use two Terrio entry points: `terrio.open_vector(bbox=...)` for the bbox
reads, since it searches the spatial index, and `terrio.open_stream` for whole and column
reads, since it selects columns. GDAL reads all of them with `pyogrio.read_arrow`, whose geometry
column, `wkb_geometry`, the values check compares as terrio's `geometry`. A FlatGeobuf stores each
feature whole, so a column read needs the same bytes as a whole read. The bytes a
bbox read needs are the header, the index nodes visited and the features found, or every feature
without an index. As for the other formats' chunks, a node or feature that several of the 16 boxes
touch counts once.

GeoPackage reads are `terrio.open_stream` against `pyogrio.read_arrow`, and the `where` request is
`terrio.sql` against `read_arrow(where=...)`, labelled `where/sql-vs-filter` too. The bytes a
GeoPackage read needs are the schema's pages and, for a bbox read through an R-tree, the nodes the
R-tree visits and the pages of the rows it gives; any other read needs the whole table, as the
fixtures have no attribute index and a row store reads a row's columns together. Over HTTP,
`terrio.open_stream` reads a GeoPackage's pages by range requests, as GDAL does, while `terrio.sql`
downloads the file first. GDAL's HTTP bbox reads of the larger GeoPackage fixtures take from about
110 s to over 300 s at the 20 ms round-trip time, so the default `--timeout` of 120 s reports
several of them as timeouts; three samples with `--timeout 300` take about 95 minutes.

Shapefile fixtures are GDAL translations of the vector sources, written with `SPATIAL_INDEX=YES`
(a `.qix` quadtree) or `NO`, and an `ENCODING`: `UTF-8`, `LATIN1`, `CP1251` or `CP932` (a
`.cpg`), or `LDID/77` (no `.cpg`, and GBK declared by the `.dbf` header's language driver id, as
older files do). Outside UTF-8, the `class` values with an `e` take a character of the encoding
(`é`, `ж`, `森` or `林`), so their decoding is compared. These characters decode alike in both
tools; terrio (glibc's iconv mapping) and GDAL 3.13.3 (GNU libiconv) decode six CP932 codes
differently, such as 0x8160 (`～` against the wave dash `〜`), and user-defined or unassigned CP936,
CP949 and CP950 codes, so the fixtures avoid them (#1278). Each fixture is a directory holding one
shapefile, since a shapefile is several files: a case's bytes include its `.shx`, `.dbf`, `.prj`,
`.cpg` and `.qix`, and its HTTP requests also include requests for sidecars that are not there
(terrio asks for each of the `.shx`, `.dbf`, `.prj` and `.cpg`, such as `poly_ldid77`'s missing
`.cpg`, and GDAL probes for sidecars). terrio reads a bbox with `terrio.open_vector(bbox=...)` and
whole and column reads with `terrio.open_stream`; GDAL reads all of them with
`pyogrio.read_arrow`. terrio searches a local file's `.qix` (both calls do, since #1424), but
downloads a URL's `.shp`, `.shx`, `.dbf`, `.prj` and `.cpg` without its `.qix`, so its HTTP bbox
reads scan the whole `.shp`. A whole or column read needs the `.shp`, `.dbf`, `.prj` and `.cpg`
(a `.dbf` row stores its fields together). A bbox read needs the `.prj`, the `.cpg`, the `.dbf`
header and the rows of the features GDAL's spatial filter finds, and either the whole `.shp` or,
through a `.qix`, the quadtree nodes shapelib's search reads and the `.shx` entries and `.shp`
records of the shapes it gives. GDAL cannot write `.sbn` indexes, so they are not measured.

GeoJSON, GeoJSONSeq and CSV fixtures are GDAL translations of the first features of the vector
sources; GDAL writes GeoJSON text sequences in WGS 84, and CSV geometry as WKT in a `WKT` column.
Text has no index or columnar layout, so every read needs the whole file and parses it whole.
terrio reads every column through `terrio.open_stream` (`full`) and `terrio.open_vector`
(`eager`), and two columns through `open_stream`; GDAL reads all three with `pyogrio.read_arrow`,
a CSV with `AUTODETECT_TYPE=YES`, terrio's default. Over HTTP, `open_stream` downloads the file
once to a temporary file and streams it from there, while `open_vector` reads the document whole.
For CSV, both keep the `WKT` column as text. GDAL detects the column types from the first megabyte
(`AUTODETECT_SIZE_LIMIT`), terrio from the whole file in a pass of its own, which its time includes.

GeoPackage tile and PNG/WebP fixtures (`geopackage-tiles`) are one 4096 x 4096 RGB image that
GDAL writes six ways: a GeoPackage in EPSG:3857 tiled 256 x 256 on the raster's own grid
(`TILING_SCHEME=CUSTOM`) with PNG, JPEG or WebP tiles and four lower zoom levels built with
average resampling, a PNG file, and a lossless and a lossy WebP file, the last three without
georeferencing. Both tools read them as GeoTIFF fixtures, through `terrio.rio` and GDAL's raster
API. A tile read needs the blobs of the tiles its windows touch at the zoom level read: the
highest, or for `overview` the level nearest a decimation by 8. A PNG or WebP read counts the whole
file as needed, which has no tiles or lower levels, so `overview` is not measured for them; for a
window it is an upper bound, as rows need only be decoded down to the window's last. terrio
memory-maps a local GeoPackage, so its local byte counts leave out what the mapping reads.
terrio reads a local GeoPackage's tiles by window, decoding only the tiles a window covers, and
reads its lower zoom levels as overviews, as GDAL does; it downloads a remote file whole.
Not measured: gridded coverages (16-bit PNG or float TIFF tiles), palette PNG and mixed
(`TILE_FORMAT=AUTO`) tiles, `GoogleMapsCompatible` tiling (the needed bytes assume the raster's own
grid), single-band, alpha and 16-bit images, and other tile sizes.

Warped VRT fixtures (`warped-vrt`) are a tile generator's reads (#1561): GDAL writes a 14400 x 7200
RGB GeoTIFF in EPSG:4326 (LZW, each band in its own plane, three block layouts), a mosaic VRT of it
with bilinear resampling and a warped VRT of the mosaic in EPSG:3857, also bilinear. Both tools
read the warped VRT in 8 rows of 12 adjacent 235 x 235 windows, each window warping its source
footprint: through one handle (`tiles`), or by N threads that each open a handle and read every N-th
row (`threadsN`), which times how readers of their own on several threads share terrio's thread
pool. A read needs the source blocks under its windows' source footprints, mapped through GDAL's
transformer and widened by a pixel for the bilinear kernel. Local reads only; `/perf-matrix` runs
it when named (`/perf-matrix warped-vrt`), its fixtures being about 1 GB. terrio warps a VRT
with its default, grid-invariant sampling, not GDAL's chunk-dependent sampling: about a third of
the values differ from GDAL's by a few levels (11 at most), so these cases are reported as
differing, with their times, and left out of the rankings, the thread-scaling summary and the
`--base` summary, which compare matching cases only.

The `xarray-reproject` format reprojects an xarray `DataArray` from UTM to WGS 84 with bilinear
resampling (#1843): `.terrio.reproject`, rioxarray's `.rio.reproject` (the `gdal` tool) and odc-geo's
`xr_reproject` (the `odc_geo` tool), onto the same grid. The array is the operations' DEM mirrored
to 8192 x 8192 pixels, built before the timing: in memory (`numpy`), or in dask chunks of 2048 x
2048 whose result is averaged whole (`dask`) or over the 512 x 512 pixels of its middle
(`dask_window`): rioxarray warps all of a dask array there too, terrio and odc-geo the chunks they
need. Each tool computes the grid in its timed call and has the same number of threads (dask's
workers for the chunks of terrio and odc-geo). The peak memory includes the source. terrio runs
GDAL 3.13's kernel (`TERRIO_GDAL_COMPAT=3.13`) with its default, grid-invariant sampling. Each
tool's output is compared with rioxarray's, pixel by pixel, to within 10: terrio and GDAL each
place a sample within 0.125 pixel of its exact position, which moves values on this noisy DEM (up
to 6.14 between them). Pixel centres must match to 1e-6 pixel, and pixels on the edge of the footprint that are
NaN for one tool only are allowed up to 1 in 100,000. The report adds terrio's time and peak
memory against the lowest of the other tools'. It needs rioxarray, odc-geo and dask, with a rasterio that uses the environment's GDAL
(conda-forge's, not PyPI's wheel), and runs locally: `/perf-matrix` does not offer it.

The `stac-cube` format reads a time series of remote COGs as one cube: STAC items opened with
`terrio.xarray.open_stac` in dask chunks of one date and 512 x 512 pixels, computed by as many dask
workers as `--threads`. The `gdal` tool reads the same chunks with GDAL in as many threads and computes the
result in NumPy: the mean NDVI, over the pixels of two classes, of 256 zones at each date (`zonal`), a
band's mean over the dates (`time_mean`), the same mean on a grid of the next UTM zone, onto which
every image is reprojected (bilinear, `next_zone`), or with every two dates taken as two images of one day, the
second one read where the first has no data (`merge_days`), and 16 windows of 256 x 256 pixels in no
order, one after another (`windows`). terrio's values are compared with those: `zonal` to within
1e-6, `windows` exactly, the means to within 0.01, or 2 for `next_zone`, where 1 value in 100,000 may
be beyond that or NaN for one tool only: on the images' edge, a mean can lack a date for one of them. It
runs over HTTP only, as most of the time is spent waiting for the server: `--latency-ms` sets how
long each answer takes. It needs xarray, dask and Shapely: `/perf-matrix` does not offer it.

GRIB fixtures are GRIB2 files that GDAL's GRIB driver writes from `terrain` data (float32,
2048 x 2048) on a regular latitude/longitude grid in EPSG:4326, one message per band, in
each data representation GDAL writes: simple packing, complex packing with and without second-order
spatial differencing, IEEE floating point, PNG and JPEG 2000, three messages each, and simple
packing in twelve messages. GDAL picks the bits a value is stored in: 12 for simple, complex and
JPEG 2000, 11 with spatial differencing, 16 for PNG; IEEE keeps float32. GDAL's default product has
no units, so no unit conversion applies. Both tools read them as GeoTIFF fixtures, as float64, with
one message (`band`, the second) in place of an overview. The warm-up file holds a message in each
data representation, so that every decoder is loaded before a timed read. A GRIB message has no
tiles: a read counts as needing the whole message of every band it reads, from each message's
length in its indicator section. That is exact for complex, PNG and JPEG 2000 packing, which decode
from the start of the message, and an upper bound for a window of simple or IEEE packing, whose
fixed-width values a reader could read for the window's rows only. `band` counts its own message
only: a reader also reads the other messages' headers to list the bands. Over HTTP, GDAL also
requests a `.idx` sidecar (a 404 from the harness's server), which its request counts include. Not
measured: GRIB1 (GDAL does not write it), CCSDS packing, bitmaps (missing values), other grids (Lambert, polar stereographic,
Mercator, Gaussian), several fields in one message, and files with an index (`.idx`). The conda
environment needs GDAL's `libgdal-grib` and `libgdal-jp2openjpeg` plugins: the warm-up file and a
fixture hold JPEG 2000 messages.

netCDF fixtures (`netcdf`) are written by GDAL's netCDF driver through its multidimensional API
(its raster API writes one variable per band): a 2-D variable `a`, then the variable read, `b`, of
three time steps of 2048 x 2048 `terrain` data in EPSG:32631 with a `_FillValue`, on a grid whose y
coordinate increases, as in GDAL's own netCDF writes and most CF files, so both tools turn it
north-up. netCDF-4 DEFLATE has GDAL's shuffle filter. Both tools open `b` by its subdataset name
(`NETCDF:"file.nc":b`), its time steps as bands, and read it as the GeoTIFF fixtures are, with one
time step (`band`) in place of an overview, which netCDF does not have. The HDF5 fixtures (`hdf5`)
are three of the netCDF-4 files named `.h5`, read as `HDF5:"file.h5"://b` by GDAL's HDF5 driver and
terrio's: without the netCDF conventions, neither finds the CRS or the geotransform, and both read
the rows as stored, south-up. A read of chunked storage needs the chunks it touches, located with
GDAL's `GetRawBlockInfo`; a read of contiguous storage needs the values it covers, a lower bound for
a reader of whole rows. GDAL's netCDF driver always writes DEFLATE with the shuffle filter, so the
two are not measured apart. terrio decodes the whole variable when it opens it, so a single window
costs a whole read. A remote file is read by range requests, its metadata and the chunks or rows a
read covers, not downloaded. GDAL's netCDF driver reads a remote file in many small sequential
requests (about 3,000 for a whole 48 MB variable over the harness's 20 ms round trip, three
minutes), its HDF5 driver in far fewer. Not measured: record
(unlimited) dimensions, groups, other filters (Zstandard, Blosc, fletcher32), packed values
(`scale_factor`, `add_offset`), north-up files, and HDF5 files not written as netCDF-4 (HDF-EOS,
HDF4). The conda environment needs GDAL's
`libgdal-netcdf` and `libgdal-hdf5` plugins.

JPEG 2000 fixtures are written by GDAL's JP2OpenJPEG driver from the GeoTIFF fixtures' data, most
with six resolution levels, so that the 8x decimated read decodes the fourth counting from full
resolution; one file has three levels (the read decodes the 4x level and decimates it) and one a
single level (it decodes full resolution). GDAL reads them with OpenJPEG, terrio with `openjp2`, a
Rust port of OpenJPEG. GDAL does not locate a JP2 file's tiles, so the harness parses the
codestream's SOT markers: a read needs the tile-parts of the tiles it touches. That is an upper
bound for a decimated read of a file with lower levels, which decodes only those levels of each
tile (the fixtures have no TLM or PLT markers to locate them), and for a window, which needs only
the precincts it covers (GDAL's default precincts are 512 x 512 at full resolution). GDAL decodes
whole blocks into its block cache (a tile, or 1024 x 1024 of the one-tile fixture) and copies
windows from them, while terrio decodes the window's area: in this format's run, whole, decimated
and single-window reads were identical to GDAL's, and the 16 windows of the uint16 9/7 file
(`u16_lossy_t1024`), threaded or not, matched by sum and count only. Not measured: several
quality layers, progression orders other than LRCP, other precinct or code-block sizes, signed,
12-bit or floating-point data. The conda environment needs GDAL's `libgdal-jp2openjpeg` plugin.

The worker environment sets `GDAL_DISABLE_READDIR_ON_OPEN=EMPTY_DIR` to avoid directory scans,
`GDAL_HTTP_MERGE_CONSECUTIVE_RANGES=YES` to enable GDAL range merging, and `GDAL_CACHEMAX=512`
for its raster cache, with `TERRIO_CACHEMAX` set to the same 512 MiB so that both tools' block
caches have one budget. The other GDAL settings apply to GDAL; Terrio uses its own I/O policies.
HTTP request and round counts therefore compare these configured workflows.

Every sample starts with both tools' in-process caches cold: terrio's block cache and its cache of
remote files' requests, and GDAL's block cache and `/vsicurl/` cache, live in the process that
reads, each sample of each tool runs in a new worker process, and the worker's warm-up reads a
file of its own, never the fixture: `_warmup` with the format's extension, or with the fixture's
extension for a format of several file types. A sample's bytes and requests therefore do not
depend on the samples before it. Within a sample the caches fill as each tool
reads: the items of `windows16` and `bbox16` share one handle (or one process, where each item
opens the file, as GeoParquet's do), and the handles of a threaded read share each tool's
process-wide remote cache. A second read in the same process, from warm caches, is not measured.
In a probe over HTTP, a GeoTIFF opened again in the same process was read from terrio's remote
cache without a request, while GDAL 3.13.3 requested nearly all of its bytes again, a window or
the whole file, with a 16 MB or a 64 MiB remote cache; both requested a Zarr store's chunks again.
Warm repeats would compare those caches more than the readers.

The two tools' remote caches get one budget too. GDAL's `/vsicurl/` cache keeps 16 MB by default
(`CPL_VSIL_CURL_CACHE_SIZE`) and terrio's 64 MiB (`TERRIO_HTTP_CACHE_SIZE`, else
`CPL_VSIL_CURL_CACHE_SIZE`): the runner sets both variables to the user's value of either one,
each keeping its own when the user sets both, or to 64 MiB when neither is set, and the results
file's first line records them (`remote_cache_bytes`). Malformed values stop every run, local
ones included. The budget matters
where a sample reads a file's bytes more than once and the file fits one budget but not the other.
Reading 16 boxes of the 54 MiB `poly_wkb_rg64k_zstd_bbox_sorted` GeoParquet file over HTTP, GDAL
3.13.3 transferred 692 MiB in 90 requests at its default and 54 MiB, the file once, in 6 with 64
MiB; terrio transferred 53 MiB in 39 requests at its default and 306 MiB in 323 with 16 MB. Results
files without `remote_cache_bytes` gave GDAL its 16 MB default, unless `CPL_VSIL_CURL_CACHE_SIZE`
was set in the environment. In a quick run of the GeoParquet fixtures over HTTP, the one budget left terrio's bytes and requests as they were and cut GDAL's bytes 2.3 to
16 times on `bbox16` and `threads1` and 2.7 to 7.8 times on `threads4`, and its single-box requests
by up to 2. The geometric mean of terrio's time over GDAL's (provisional; load average 0.5 before,
3.7 after) went from 0.19 to 0.40 on `bbox16` and from 0.23 to 0.47 on `threads4`. GDAL's counts
did not change for a GeoTIFF window or whole read and a Zarr window, over HTTP and S3, a Shapefile
bbox read through its `.qix`, over both, and a GeoPackage bbox read over HTTP; its GeoPackage
`bbox16` reads took 3 to 5% fewer requests, and its Shapefile bbox read without an index 114
requests over HTTP instead of 134. The netCDF figures above were not measured again. A file larger
than 64 MiB can still be read more than once by either tool.

The HTTP source is plain HTTP, which both tools read over HTTP/1.1. Terrio's client speaks
HTTP/1.1 only. GDAL 3.13.3, with `GDAL_HTTP_VERSION` unset, negotiated HTTP/2 over TLS in the probe
below, and over plain HTTP it sent HTTP/1.1 with no h2c upgrade. The matrix does not measure
HTTP/2: over HTTPS, the probe found GDAL's requests, bytes and connections the same under both
versions in every case but threaded GeoParquet reads, where they varied from sample to sample under
either version, and it did not establish a difference in GDAL's times with 3 samples per case
under load.

The probe was a one-off run and is not kept in the repository, so it cannot be rerun from here. It
used the matrix's own worker, reading over HTTPS from a local Python server that offered HTTP/2 and
HTTP/1.1 with 20 ms latency. It ran twice. In the first run, the first response on a new connection
waited two more round trips, to model TCP and TLS setup; a few reused client ports skipped that
delay, which favours HTTP/1.1. The second run had no setup delay. GDAL ran with
`GDAL_HTTP_VERSION=2TLS` and with `1.1`, 3 samples per case. The cases were a COG's window, 16
windows, 4 and 8 threads, whole and overview reads, and a GeoParquet file's bbox, 16 bbox,
threaded and whole reads.

The counts, from the server's log, agreed in both runs, with the threaded GeoParquet exception
above; the rounds of threaded reads also varied from sample to sample under either version. Over
HTTP/2, GDAL still opened 12 connections for the COG's 4-thread read and 24 for 8 threads, and put
at most 2 requests on one connection at once.

In the run with the setup delay, GDAL's median times over HTTP/2 were 0.91 times HTTP/1.1's on the
whole COG read and 0.99 to 1.25 times on the COG's window, 16-window, 4-thread and 8-thread reads
and the GeoParquet bbox and 16-bbox reads (provisional: load 6 to 16 on 32 CPUs). The times of the
other cases were not kept.

The probe server itself differs by protocol in both directions: over HTTP/2 it sent a whole 56 MB
file in 0.13 to 0.17 s against 0.16 to 0.19 s, and 30 sequential 1 MB ranges 7 to 12% slower.

A local file is read from the OS page cache after its first read. `--source cold` adds a third
source, on request: the local path, dropped from the page cache before each sample of each tool,
without root. After its warm-up, the worker flushes each of the fixture's files (`fsync`) and
calls `posix_fadvise(POSIX_FADV_DONTNEED)` on it. It counts the files' pages in the page cache
with `mincore` before and after, and records them with the bytes the worker process read from
block devices during the open and read (`read_bytes` of `/proc/self/io`, `disk KiB` in the
report). That count includes any other file the process reads then, such as a library loaded on
first use, so it is an upper bound on the fixture's storage reads. A sample whose pages did not
all leave the page cache, for example pages another process maps, is reported as an error rather
than timed as cold, as is a sample that read nothing from a block device (network and FUSE file
systems). When `cold` is among the sources, the runner reads the
fixture into the page cache before each warm case, so a warm case never follows a cold one
uncached. The report compares each tool's cold time with its warm local time over
the cases read both ways. Cold reads need Linux, fixtures on a local file system that caches
in the page cache (ext4 or XFS, not tmpfs or ZFS, whose own cache `mincore` does not see), and
fixtures the user owns or can write: `mincore` reports other files' pages as cached.

`--source s3`, on request, reads the HTTP source's files as `s3://perf-matrix/<file>` through each
tool's own S3 client: terrio's `s3://` reader and GDAL's `/vsis3/`, both pointed at the harness
server with `AWS_S3_ENDPOINT` (plain HTTP, path-style requests) and signing every request with dummy
keys. S3 samples run without the user's AWS profile, session token, role, configuration and
credentials files and GDAL configuration file; local and HTTP samples keep the user's environment.
The server emulates S3: it answers the same files, latency and byte counts as `http`, and bucket
listings (`ListObjects` v1 and v2) with the fixtures' keys and sizes (not the harness's results
files): every file under the prefix without a delimiter, or with `delimiter=/` one level,
subdirectories holding a file as common prefixes, in pages of `max-keys` entries (0 to 1,000)
continued by a token or marker, the last entry of the previous page. The fixture's own prefixes are
walked before its timed samples. A marker inside a common prefix is compared as a key rather than
rolled up into the prefix as S3 does. A GET of the bucket with another delimiter, an
`encoding-type`, a non-integer or negative `max-keys`, or another parameter (a sub-resource such as
`?location`) is refused (400); a `HEAD` of the bucket finds it. The report counts request rounds for
each source apart. The two sources differ by the tools' S3 paths: signing, URL building, how the
file size is learned, and listings, which plain HTTP cannot answer. In a quick run both tools read
identical values from both sources, and terrio sent the same requests over both. GDAL 3.13.3's
`/vsis3/` sent one request fewer per file on GeoTIFF, FlatGeobuf and GeoParquet reads (2 against 3
for a whole GeoTIFF), 1,016 against 1,028 on a Shapefile bbox read, and four more on a GeoPackage
bbox read (71 against 67), its listings. On a Zarr v2 store it lists the store instead of probing
for missing files: a window took 10 requests in 7 rounds against 16 in 13. On a v3 store it still
probes each missing file, its dimensions' included, and follows each 404 with a listing of it as a
directory: a window took 23 requests in 20 rounds against 15 in 12. As an emulation, the server does
not verify signatures, answers a missing key with an HTML 404 rather than S3's `NoSuchKey` XML,
gives objects no `ETag` or `Last-Modified`, and answers GDAL's probes outside the bucket
(`/y/zarr.json`, which S3 would read as bucket `y`) from the served directory. Not measured here:
virtual-hosted URLs, HTTPS and credential lookup (environment keys only). `--source s3-public`
(Real data, below) reads two public objects from AWS S3 itself, unsigned and over HTTPS; signed
requests to a real service (MinIO or a private bucket) are not measured.

The report ranks the worst cases, gives the geometric mean of the time ratios for each value of
each axis (by codec, layout, access pattern and source), and lists matching-checksum cases with
more request rounds than GDAL, bytes above 1.25 times GDAL plus 64 KiB, or bytes above 1.5 times
the estimated need plus 256 KiB. A slow axis value points to
one area of code (decoding, copying into the output, fetching, threading or opening), so one pull
request can fix all the cases of that area, with the matrix's numbers before and after.

### Operations

The `warp`, `terrain` and `vectorize` formats time raster operations rather than reads. They run
on the GeoTIFF fixture `f32_none`: a 4096 × 4096 Float32 DEM in UTM zone 31N (EPSG:32631, 10 m
pixels), uncompressed, as a COG with overviews; proximity runs on `u8_none`, its 8-bit
counterpart, and polygonize on a class map (below). Their files sit in the GeoTIFF fixture
directory, so `fixtures --format warp` makes the GeoTIFF fixtures (`fixtures --format vectorize`
also makes the class map). Each access pattern is one operation:

| Format | Operation | terrio | GDAL | Tolerance |
|---|---|---|---|---|
| `warp` | `near`, `bilinear`, `cubic`: to EPSG:4326 at GDAL's default size (4744 × 3367) | `terrio.warp` | `gdal.Warp` | near 0, others 1e-2 |
| `warp` | `bilinear_ts8192` (about 2x upsampled), `bilinear_ts1024` (about 4x downsampled, from an overview) | | | 1e-2 |
| `warp` | `average_ts1024` | | | 1e-2 |
| `terrain` | `slope`, `hillshade` | `terrio.dem`, GDAL 3.13 arithmetic | `gdal.DEMProcessing` | 0; hillshade 1 (Byte) |
| `terrain` | `aspect` | `terrio.dem`, GDAL 3.12 arithmetic | `gdal.DEMProcessing` | 1e-4 degrees |
| `terrain` | `proximity`: pixel distances to the 255s | `terrio.proximity` | `gdal.ComputeProximity` | 0 |
| `terrain` | `calc`: `sqrt(abs(A)) * 2 + A / 3` | `terrio.calc` | `gdal_calc.py`'s `Calc` | 0 |
| `vectorize` | `polygonize`, `polygonize8` (8-connected): polygons of the class map | `terrio.polygonize` | `gdal.Polygonize` | totals 1e-9 |
| `vectorize` | `contour`: lines every 200 m | `terrio.contour` | `gdal.ContourGenerateEx` | totals 1e-10 |

An operation receives the input's local path and returns its output in memory: a `terrio.Raster` or
`terrio.Layer`, or a GDAL `MEM` dataset. The time is that call, reading the input from the OS page
cache included. Before the timed call, the worker runs the same operation on the warm-up file, so
that one-time costs (CRS database, thread pools) are reported as `init`. Operations run from a local
path only. `--threads` sets both tools' threads: Rayon's, `GDAL_NUM_THREADS`, and `gdalwarp`'s
`NUM_THREADS` with `-multi`. Cases ending in `_t1` run with one thread in both tools.
With `GDAL_NUM_THREADS=4`, GDAL's terrain took more CPU and wall time than with 1 on the
development machine (hillshade about twice the wall time), so the `_t1` terrain cases are GDAL's
faster setting. GDAL's proximity and `gdal_calc.py` (NumPy) compute in one thread.

terrio's warp runs in its GDAL reproduction mode: `kernel_version="3.13"` and
`grid_invariant=False`. Its default grid-invariant sampling gives other values, so its time
would not compare equal work. The terrio aspect has no GDAL 3.13 arithmetic: the 3.12 arithmetic
differs from GDAL 3.13.3's by float32 rounding, one float32 step (3.05e-5 degrees between 256
and 360) at most on the fixture. GDAL 3.13's hillshade rounding depends on the CPU, hence one
level of tolerance.

After the timing, each terrio sample of `warp` and `terrain` computes GDAL's output in its own
process and compares the two outputs pixel by pixel, with the rules of
`scripts/compare_ops_with_gdal.py` except for nodata, where it is stricter (below). Shape, data
type, CRS, geotransform (to 1e-6 pixel) and nodata must match. A float nodata is compared as the
output's type holds it: `gdal_calc.py` records float32's largest value as `3.402823466e+38`.
Then every pixel counts, nodata included (that script compares only the pixels valid in GDAL's
output): equal values (NaN with NaN) agree, and any other pixel differs by its absolute
difference. A case is `exact` when no pixel differs and `within_tol` when every pixel is within
the case's tolerance. The report lists the within-tolerance cases with their differing pixel
count and maximum difference. Otherwise, the case is `DIFFER`, with the number of pixels
beyond the tolerance, and is not ranked. `average_ts1024` differs at pixels on the edge of the
output's footprint (about 0.1% of them). This is the area-weighting difference that the
`ops` conformance suite records for #703. The warp tolerances are those of
`scripts/compare_ops_with_gdal.py`: 0 for nearest, 1e-2 for the other resamplings.

The `vectorize` format turns rasters into features. Polygonize runs on `u8_classes`, a class map
that `fixtures --format vectorize` derives from the DEM: its elevations in 15 classes 200 m
apart, a Deflate COG whose noisy class edges make 645,832 polygons (317,596 8-connected).
Contour runs on `f32_none`, every 200 m (440,113 lines). The output is a `terrio.Layer` or a
GDAL vector `MEM` dataset, with GDAL's fields as `gdal_polygonize` (`DN`) and
`gdal_contour -a ELEV -i 200` (`ID`, `ELEV`) write them. Both tools trace in one thread
(each tool's read of the input may use `--threads`), so the format has no `_t1` cases. Each terrio
sample then computes GDAL's output in its own process. The comparison follows
`scripts/compare_vector_ops_with_gdal.py` (polygonize) and
`scripts/compare_analysis_bindings_with_gdal.py` (contour), with each feature matched by its
vertices in place of their rasterized round trip and Hausdorff distance: feature count and CRS
must match, and each of terrio's features must match one of GDAL's with the same value and the
same vertex sequence, bit for bit (through a 128-bit hash), in each ring or line. Where a ring
or a closed line starts, which way a ring or line runs and the order of a polygon's holes are
left out (a polygon's shell is still compared as its shell): the two tracers choose them
differently. A feature without a match differs. Each value's total area (polygons) or length
(lines) must then agree within 1e-9 or 1e-10 relative, the conformance scripts' relative
tolerances (without the contour script's absolute one); a single tiny ring's area or length,
summed from another start, can differ by more. A case is `exact` when every feature matches and
every total agrees, so `exact` means the same features, not the same start or direction. A total
beyond its tolerance makes the case `DIFFER`.

The `rasterize` and `zonal` formats time the two directions between features and pixels:

| Format | Operation | terrio | GDAL | Tolerance |
|---|---|---|---|---|
| `rasterize` | `burn`, `burn_all_touched`, `burn_t1`: 1s into a Byte raster | `terrio.rasterize` | `gdal.Rasterize` | 0 |
| `rasterize` | `attribute`, `attribute_all_touched`: the `value` field into a Float32 raster | | | 0 |
| `zonal` | `polygons`, `polygons_all_touched`, `polygons_t1`, `blocks`: count, sum, mean, min and max of `f32_none` per zone | `terrio.zonal_stats` | `gdal raster zonal-stats` (`gdal.Run`) | 1e-9, relative |

`rasterize` burns each FlatGeobuf fixture with a spatial index, `poly_index` (400,000 polygons)
and `line_index` (400,000 lines), on 25 m pixels over the fixtures' 100 km extent (4000 × 4000).
Both tools start from 0 without nodata, and its pixels are compared as the other operations'.
`fixtures --format rasterize` makes the FlatGeobuf fixtures.

`zonal` summarizes `f32_none` over polygons that `fixtures --format zonal` writes beside the
GeoTIFF fixtures. `polygons` has 20,000 irregular polygons with vertices 12 to 200 m from their
centre, clustered, some overlapping or crossing the raster's edge, with vertices rounded to the
centimetre as the vector fixtures' (a few fall on pixel edges). `blocks` has 16 squares of
1024 × 1024 pixels that tile the raster. GDAL's route is its zonal statistics command (GDAL 3.13.3) with
its default strategy (zone by zone); the pixel counts are GDAL's `default` (pixel centre in the
zone) and `all-touched`. Zones are matched by their `id`, and a statistic agrees when it is equal
or missing in both tools (null, or NaN: GDAL gives an empty zone's mean as NaN and its min and
max as null). Otherwise it differs by `|terrio - GDAL| / max(1, |GDAL|)`, infinite where one tool
has no value; the tolerance allows sums in another order. The results file records the largest
difference's zone, statistic and values (`worst`). The warm-up runs on its own small raster and
zone in the DEM's CRS, because terrio refuses zones with a CRS over a raster without one. GDAL's
rasterize and zonal statistics compute in one thread. The `polygons` cases differ from GDAL in
known ways: terrio gives the sum of a zone holding no pixel as null and GDAL as 0, and with all
touched a few zones with a vertex on a pixel edge count one pixel more than GDAL's. Those cases
are therefore labeled `DIFFER`, with the count of values beyond the tolerance, and are not
ranked.

The `vector-ops` format times vector operations on the FlatGeobuf fixtures without a spatial
index, from the path to the features in memory:

| Format | Operation | terrio | GDAL | Tolerance |
|---|---|---|---|---|
| `vector-ops` | `reproject`: 400,000 polygons to EPSG:4326 | `Layer.to_crs` | `gdal.VectorTranslate(dstSRS=...)` | 0 |
| `vector-ops` | `simplify`: 400,000 polygons, 10 m, topology-preserving | `terrio.simplify` | `gdal.VectorTranslate(simplifyTolerance=...)` | 0 |
| `vector-ops` | `clip`: 400,000 lines to the middle half of the extent on each axis | `terrio.clip_vector` | `gdal vector clip` (`gdal.Run`) | vertices 1e-9, relative |
| `vector-ops` | `buffer`: 400,000 lines, 5 m, 8 segments a quadrant | `terrio.buffer` | `gdal vector buffer` (`gdal.Run`) | symmetric difference 5e-4, relative |
| `vector-ops` | `clip_polygons`: the 398,545 valid polygons to the middle half of the extent on each axis | `terrio.clip_vector` | `gdal vector clip` (`gdal.Run`) | symmetric difference 1e-9, relative |
| `vector-ops` | `buffer_polygons`: the 398,545 valid polygons, 5 m, 8 segments a quadrant | `terrio.buffer` | `gdal vector buffer` (`gdal.Run`) | symmetric difference 5e-4, relative |

Some of the synthetic polygons self-intersect (1,455 of 400,000 with GEOS 3.15.1), which
terrio's clip and buffer refuse as invalid input, so those two run on the lines and on the valid
polygons, `poly_valid_noindex`, which GDAL selects with GEOS's `ST_IsValid` (SQLite dialect).
Outputs are compared by the sources' `id`: a clip splits a line that leaves and re-enters the box into parts, one feature each in a single-type layer, so each
`id`'s geometries are compared as their single parts, each normalized by GEOS (ring starts and
orientation, line direction), in any order. An `id` whose parts have the same WKB as GDAL's is
identical. Otherwise polygons differ by the area of their symmetric difference over the larger
area, within each case's tolerance in the table (5e-4 for buffers, as in
`scripts/compare_topology_with_gdal.py`; 1e-9 for `clip_polygons`), and lines part by part
by the largest difference of their vertices over the largest coordinate (a different part or vertex
count differs beyond any tolerance). With a tolerance of 0, any difference is beyond it. Attributes
other than `id` are not compared. A missing `id`, no `id` field or another CRS makes the case
`DIFFER`. `/perf-matrix` with no format leaves `vector-ops` out (each buffer sample and its
comparison take a minute or more): request it by name.

`clip` matches GDAL's parts `id` for `id` within 1e-9, relative, on this fixture: in the author's run
of the case 0 of the 105,480 clipped features differed (`values: exact`), and `terrio.clip_vector`
against `gdal vector clip` on the 384 self-crossing lines of the fixture and 3,000 others, compared in
the order of the parts, differed on none. A line that crosses itself is split at the crossing, as GDAL's
GEOS overlay splits it; terrio's clip splits it likewise, and so does a line that touches itself or the
box edge at a vertex. It is not a claim of parity on every input. Known differences: where a line ends
exactly on the box edge from outside, GDAL keeps a lone point in a single-type layer and terrio drops it
(2 of 36,000 ids of random float lines); and degenerate lines may differ, such as three or more segments
through one point (the node can land a last bit apart) and collinear overlaps (the order of the pieces).
`clip_polygons` matches GDAL's parts `id` for `id` after GEOS's normalization (all 104,923 clipped
`id`s, checked with `terrio vector-clip` against `gdal vector clip`).

### Command line

The `cli` and `cli-vector` formats time terrio's commands against GDAL's programs, each run as a
process to completion: process start, argument parsing, the read and the output written to local
disk. terrio runs as `python -P -m terrio`, the `terrio` command that `pip install terrio`
installs (the interpreter, then the extension module's command line); `-P` keeps the working
directory from shadowing the build installed or on `PYTHONPATH` (`--base`), so these formats need
Python 3.11 or later (CI runs 3.12). `--terrio-bin PATH` also times terrio's command-line binary,
the `terrio` of `cargo install terrio-cli` (build it with `cargo build --release -p terrio-cli`),
as a third tool, `native`, in each case, alternating with the other two: the same commands without
the interpreter, its output compared with GDAL's as the Python entry's, and its time over GDAL's
reported beside terrio's (`native ... x`). The run records the binary's path and `--version`. A
failed `native` sample drops only its ratio; a native output that differs from GDAL's drops it
too and labels the case DIFFER (`native output differs`), listed with the mismatches. The option
is for `cli` and `cli-vector` only: the MCP server starts its commands with the interpreter, and
the CI workflow builds no binary. GDAL's
reference is its classic programs (`gdalinfo`, `gdal_translate`, `ogr2ogr`), not GDAL 3.11's
`gdal raster ...` and `gdal vector ...` forms; they all come from `gdalinfo`'s directory (beside
the interpreter, a conda environment's, else on `PATH`), whose `gdalinfo` must be the version of
the GDAL bindings.

| Format | Command | terrio | GDAL |
|---|---|---|---|
| `cli` | `info` | `terrio info --json` | `gdalinfo -json` |
| `cli` | `translate_window`: a 2048 x 2048 window to an uncompressed GeoTIFF | `terrio translate --srcwin` | `gdal_translate -srcwin` |
| `cli` | `convert_cog`: the whole raster to a DEFLATE COG, copying its overviews | `terrio convert -f COG` | `gdal_translate -of COG` |
| `cli-vector` | `convert_gpkg`: 400,000 polygons from FlatGeobuf to GeoPackage | `terrio convert` | `ogr2ogr -f GPKG` |

The raster commands read `u16_deflate_p2`, the vector one `poly_index`, from a local path and over
the harness's HTTP server, with its latency and bandwidth (`--latency-ms`, `--bandwidth-mbps`):
terrio's commands open the `http://` URL, GDAL's programs `/vsicurl/` and the URL. An HTTP case
gives requests, rounds and the bytes the server sent, from the command's start (the warm-up's are
not counted). `init` is the same tool's `info` of the warm-up file, a process start alone; over
HTTP it also waits for that file's requests, so a process start is read from the local rows. A
local case's bytes are every byte the process read, its own
start included (Python's modules for terrio, `proj.db` for GDAL), and `need` is the input file's
size. Peak memory is the command's own; a command forked from the harness's worker reports at
least about 14 MB (`true` started the same way reports 13.5 MB). After each terrio sample its output is compared with GDAL's:
`info`'s size, geotransform (within 1e-12 relative or 1e-8), band count and each band's type and
nodata, not its CRS or metadata, so an `info` case's "exact" covers those fields only; a raster's
every pixel and overview level; a vector's features. GDAL's reference output is written once per
case, untimed; a reference that takes over 900 s is the case's error. `gdal_translate -of COG`
and `terrio convert -f COG` both copy a source's overviews by default, so the `cli` COG case gives
both their defaults (before terrio copied them, the case had terrio compute them with cubic
resampling and GDAL average them: 5,418,546 of 22,282,240 overview values differed).

A run on 3 December 2026 (32-CPU desktop, load 6.8 to 9.9, 20 ms latency) gave process starts
(`init`, local) of 7 to 13 ms for the binary, 21 to 37 ms for `python -m terrio` and 18 to 34 ms
for GDAL's programs; every output equal to GDAL's. Over HTTP terrio's `info` made 1 request against
GDAL's 3. `convert` of the FlatGeobuf over HTTP downloads the whole file in 2 requests and converts
the layer whole, as remote FlatGeobuf inputs do not stream: it peaked at 1.4 GB against 143 MB for
`ogr2ogr` (72 requests) and 142 MB for the local conversion.

The `mcp` and `mcp-vector` formats run the same commands as tool calls to terrio's MCP server
(`terrio mcp`, started as `python -m terrio mcp` with `PYTHONSAFEPATH=1`, which the commands it
starts inherit, as `-P` for `cli`), against the same GDAL programs, so a case compared with its
`cli` twin gives the cost of the MCP layer. terrio's read is one `tools/call` on a warm session; its
`init` is a cold session: the server's start, `initialize` and an `info` call of the warm-up file.
The server runs each call as a `python -m terrio <command>` process of its own, so a warm call costs
at least the command's process. The server checks whether the command has exited about every tenth
of the time it has run, 1 to 50 ms apart, so a call's reply waits up to about a tenth of the
command's time for the next check, and the `mcp` rows measure that wait too, not only the command.
When the server checked every 50 ms, a quick run timed `info` at 53.9 ms as a tool call against 34.0
ms as a command; the gap with the adaptive check has not been measured. `info`'s output is the JSON
document of the reply's text, followed by nothing but `terrio: warning:` lines, which `cli` leaves
in its standard error: the server appends the command's standard error and cuts a text over 100,000
bytes. The server's own standard error goes to a temporary file, whose last line a session that ends
early reports. Peak memory is the largest of the server and the commands it ran, the warm-up's
included; bytes are not counted (the report prints `-`), as the commands are the server's children.
The runner kills only a timed-out worker; the worker's end closes the server's standard input, and
the server then exits, killing the command it runs. These formats are selected by changes to the
server and how it starts (`crates/terrio-cli/src/mcp.rs`, `lib.rs`, the Python command line); the
commands' own changes select `cli` and `cli-vector`. They read local files only.

### JavaScript (Node.js)

`run --js` adds, to the `geotiff`, `zarr` and `geoparquet` runs, three readers in Node.js: terrio's
lean WebAssembly module of the format, the full `terrio-js` module and a reference JavaScript
library; `--js-web` adds the full module's threaded and memory64 builds. Each reads the same
fixtures in the same access patterns as terrio's Python module and GDAL, which stay in the row, and
gets its own time ratio to GDAL and values check against GDAL's; a failure of either drops only its
own ratio. `js/bench/matrix.mjs` runs one sample in a Node.js process of its own, started by the
matrix's worker: it times the warm-up file's open and read (`init`, the module or library loaded
with it), then the open and the read, and takes the bytes read (`rchar`, local reads), the peak
memory (`VmHWM` of the Node.js process, taken before a table's checked column is built) and the
values read; the worker hashes and sums those as it does a Python reader's. `rchar` counts every
byte the Node.js process read through system calls during the open or the read, the fixture's and
any other file's (a module loaded on first use); the script reads `/proc/self/io` for it, and the
bytes of that read, measured once from two back-to-back probes, are subtracted from each interval.
The report ranks a reader against GDAL in every case whose values match GDAL's, whether terrio's
Python samples succeeded or not; its ratio to terrio's Python time covers only the cases whose
Python samples all succeeded and match GDAL's, with its own case count. HTTP requests are counted by the server from the timed open, as for the
other tools (`process.hrtime` and Python's `perf_counter` share Linux's `CLOCK_MONOTONIC`).
The report lists each reader's ratios by source: `local`, `cold`, `http` and `s3`.

| Format | terrio | Reference | What a reader cannot do (the case's error) |
|---|---|---|---|
| `geotiff` | `terrio_js`: `terrio-js/cog`, `openCog` then `read`; `terrio_js_full`: `terrio-js`, `openUrl`, `read`, then `readBand` per band | `geotiff_js`: geotiff.js 3.0.5, `fromFile` or `fromUrl`, `readRasters` (`readRGB` for a YCbCr JPEG) | `terrio_js`: LERC; `geotiff_js`: WebP (its decoder needs `createImageBitmap`, which Node.js lacks) |
| `zarr` | `terrio_js`: `terrio-js/zarr`, `openZarr` then `read`; `terrio_js_full`: `openUrl` (`format: "Zarr"`), `read`, `readBand` | `zarrita`: zarrita 0.7.7, `FileSystemStore` or `FetchStore`, `zarr.get` | |
| `geoparquet` | `terrio_js`: `terrio-js/geoparquet`, `openGeoParquet` then `read` (GeoJSON); `terrio_js_full`: `openUrl`, `read`, then `toGeoJSON` | `hyparquet`: hyparquet 1.34.1 with hyparquet-compressors 1.1.3, `parquetReadObjects` | `terrio_js` and `terrio_js_full`: an attribute filter (`where`); `hyparquet`: a bbox (`bbox`, `bbox16`, threads) |

What they read, and how it differs from the Python tools:

- terrio's modules read through `fetch`. A local source is read through a `fetch` that answers
  their range requests from the file (`fileFetch` in the script): that is how the lean modules read
  a local file in Node.js, not a separate local reader. The full module is read the same way,
  through `openUrl`, so that the difference between it and the lean module is the module, not the
  I/O path: `open(bytes)`, which holds the whole file, is not measured. `read` returns a dataset
  (the window or bbox, in memory), of which the script takes each band as a typed array
  (`readBand`) or the GeoJSON (`toGeoJSON`), and frees it.
- A table's values are its `id` column (`value` when `id` is not read) and its row count, as the
  sum check of the Python tools: terrio-js returns GeoJSON and hyparquet row objects, so their
  geometry is read but not compared, and a GeoParquet case matches by sum and count at most
  (`checksum_match`), never `exact`. A raster's values are hashed as the Python tools' are.
- The overview access reads the overview of exactly an eighth of the raster's size, whole: the
  level GDAL's 8x decimated read takes. The `columns` access reads the geometry and the two columns
  in every reader (hyparquet is given the geometry column by name).
- `threadsN` opens N handles at once in the one Node.js thread, each reading every Nth window or
  bbox, concurrently through promises. The lean, full, and memory64 WebAssembly modules are
  single-threaded (the `--js-web` threaded build decodes on its `--threads` worker pool), and
  geotiff.js runs without its worker pool, while terrio's Python module decodes on `--threads`
  threads.
- `cold`: as for the Python tools, the fixture leaves the page cache after the warm-up and before
  the open. The script prints `ready` once warmed up, the worker evicts the fixture (`cache_pages`,
  `resident_before` and `resident_after`, as `evict` counts them) and answers `go`; the sample is
  rejected unless the fixture left the cache and the Node.js process read from a block device
  (`disk_bytes`: `read_bytes` of `/proc/self/io` over the open and the read, so any file read then
  counts, a module's included). The eviction is neither `init` nor the read, as for the Rust
  program.
- `s3`: the Node.js readers have no S3 client. They read the object's URL, `s3://perf-matrix/<file>`
  as `http://127.0.0.1:PORT/perf-matrix/<file>`, the path-style form of a public bucket, from the
  harness's server, unsigned and without a listing. The bytes and requests are those of `http` (the
  rounds can differ with the timing); only the Python tools and GDAL, whose clients sign and list,
  differ. This measures the
  readers against the S3 emulation (#1480), not a signing client. `s3-public` is not read (the
  case's error says so).
- `terrio_js_threads` and `terrio_js_memory64` (`--js-web`) are the full module's `terrio-js/threads`
  and `terrio-js/memory64` builds, loaded through `terrio-js/load` from the package `node js/build.mjs`
  builds. `load` falls back to another build when one does not run, silently: the script refuses a
  sample whose `features().build` and `threads` are not the ones asked for (a pool that did not
  start included, except with `--threads 1`, where `load` skips `initThreadPool`,
  `features().threads` reports 1, and the sample is accepted and runs on the calling thread), so a
  threaded or memory64 sample is never a single-threaded module's. The thread pool has `--threads`
  threads. memory64 needs Node.js 24 or later.

In the author's quick run (one sample per case, Node.js 24.24, terrio's Python module 0.12.0 from a
locally installed wheel of unverified commit and terrio-js 0.13.0, a load average of 6 to 17 on 32
CPUs, so the times are provisional; values, bytes and requests are not), over every fixture of each
format in the accesses `window`, `windows16`,
`full`, `overview` (GeoTIFF), `band` (Zarr), `bbox`, `bbox16`, `columns` and `where` (GeoParquet) and
`threads4`, from the four sources: 332 GeoTIFF cases, 264 Zarr cases and 240 GeoParquet cases:

| Format, reader (cases) | Values | Reader time / GDAL's: local, cold, http, s3 | Reader time / terrio's Python |
|---|---|---|---|
| `geotiff`, `terrio_js` (311) | exact; fails on LERC (20) and once timed out (below) | x3.26, x2.90, x0.99, x1.22 | x1.76 |
| `geotiff`, `terrio_js_full` (332) | exact, LERC and WebP included | x4.61, x4.02, x1.15, x1.41 | x2.25 |
| `geotiff`, `terrio_js_threads` (332) | exact | x4.17, x3.57, x1.07, x1.31 | x2.05 |
| `geotiff`, `terrio_js_memory64` (332) | exact | x5.35, x4.71, x1.26, x1.55 | x2.55 |
| `geotiff`, `geotiff_js` (292) | exact but WebP (fails, 20) and the YCbCr JPEG (differs, 20: sums within 0.1%) | x6.37, x5.10, x3.95, x4.82 | x4.91 |
| `zarr`, `terrio_js` (262) | exact | x2.36, x3.24, x0.13, x0.40 | x2.24 |
| `zarr`, `terrio_js_full` (262) | exact | x2.27, x3.05, x0.12, x0.40 | x2.16 |
| `zarr`, `terrio_js_threads` (262) | exact | x2.07, x2.83, x0.12, x0.38 | x2.03 |
| `zarr`, `terrio_js_memory64` (262) | exact | x2.52, x3.48, x0.13, x0.42 | x2.35 |
| `zarr`, `zarrita` (262) | exact | x1.88, x2.27, x0.13, x0.43 | x1.98 |
| `geoparquet`, `terrio_js` (200) | sum and count; `where` fails (40) | x1.62, x1.62, x0.96, x0.92 | x4.85 |
| `geoparquet`, `terrio_js_full` (200) | sum and count; `where` fails (40) | x1.55, x1.56, x0.95, x0.90 | x4.71 |
| `geoparquet`, `terrio_js_threads` (200) | sum and count; `where` fails (40) | x1.53, x1.51, x0.95, x0.91 | x4.67 |
| `geoparquet`, `terrio_js_memory64` (200) | sum and count; `where` fails (40) | x1.82, x1.80, x1.08, x1.02 | x5.43 |
| `geoparquet`, `hyparquet` (120) | sum and count in `full`, `columns` and `where`; the 120 bbox reads fail | x2.90, x2.62, x1.47, x1.40 | x6.79 |

Two Zarr cases have no GDAL sample (GDAL timed out after 120 s: `v2_zlib_c512` `threads4` over
S3, `v3_cube12_all_bands` `threads4` cold), and `terrio_js`'s cold `u8_rgb_webp` `threads4` read
timed out once: a Node.js process that did not exit after printing its sample (a reproduction under
`strace` showed it waiting on a thread at exit). It stopped when the script no longer forced the exit
and stopped reading its standard input; which of the two mattered was not isolated. The script now
ends the process itself only for the threaded module, whose pool keeps it alive, and the case reads
in 0.50 s (exact) on a rerun.

What the full module, its builds and the libraries cost, against the lean module (geometric means of
the reader's time over the cases both read; the memory is `VmHWM` of the Node.js process, a median):

- The full module is slower than the lean one on GeoTIFF, x1.27 over all cases (local x1.43, HTTP
  x1.16) and x2.01 on the `overview` access, whose reads take a few milliseconds: opening a GeoTIFF
  through `openUrl` takes 22 ms locally (median) where `openCog` takes 1.4 ms (45 against 24 ms over
  HTTP). The same open costs nothing more for Zarr, and GeoParquet takes x0.97 of the lean module's time
  through the full module. The full module's median peak memory is 246 MB for GeoTIFF where the lean
  module's is 167 MB and geotiff.js's 139 MB, 255 MB for Zarr (lean 189, zarrita 149) and 572 MB
  for GeoParquet (lean 505), and its first open and read (`init`) takes 112 ms against 56. The cause of the
  slower open is not investigated here; the lean module links no CRS engine.
- The threaded build, with a pool of `--threads` (4), reads x0.91 as long as the single-threaded full
  module on GeoTIFF (`full` x0.74, `threads4` x0.83, a single small window x1.04), x0.94 on Zarr and
  x0.99 on GeoParquet, where the work stays on the calling thread; it takes 317 MB (GeoTIFF),
  338 MB (Zarr) and 698 MB (GeoParquet) at the median, and 176 ms of `init` (GeoTIFF), which starts the pool.
- The memory64 build is x1.13 (GeoTIFF), x1.09 (Zarr) and x1.15 (GeoParquet) the full module's
  time, as the README says (7 to 17% slower); it reads the same bytes. On Node.js 22 `load` falls back
  to the 32-bit module, the script refuses that sample (`loaded terrio-js, not terrio-js/memory64`),
  and the case reports the error.
- Over HTTP the full module sends the requests and bytes terrio's Python module sends, with some
  differences: of the 83 GeoTIFF cases over HTTP, it sends more requests in 30, fewer in 7, and
  reads over 10% more bytes in 21; of the 50 GeoParquet cases, more requests in 20, fewer in 28,
  more bytes in 16. The requests and bytes of every Node.js reader over `s3` are those over `http`,
  in every case it read both ways (as the sources are built: the same server, no signing, no listing).
- terrio-js reads 16 windows of the 12-band Zarr cubes over HTTP with the bytes they need (85 and
  81 MiB, 194 and 63 requests), keeping chunks between reads, where terrio's Python module (0.12.0)
  transfers 277 and 190 MiB (626 and 146 requests) and zarrita 341 and 190 MiB. For 16 windows of
  `u16_zstd_p2` terrio-js/cog now sends the 31 requests of terrio's Python module (it sent 69 in
  the earlier run), for the same 19.0 MiB; geotiff.js sends 164 requests and 23.7 MiB.

The libraries are installed, pinned and unsaved, in the ignored `js/node_modules`, and terrio's
modules built for Node.js in `js/pkg-node` (`--js DIR` names another directory) and, for the
threads and memory64 builds, the web package of `node js/build.mjs` in `js/pkg` (`--js-web DIR`); the
results' first line records Node.js's version, the libraries' and terrio-js's. `js/bench/bench.mjs` stays as it is: it times
the full module's decoding and writing of real files and its thread pool, which the matrix does not.

```sh
npm install --prefix js --no-save --no-package-lock geotiff@3.0.5 zarrita@0.7.7 @zarrita/storage@0.2.1 hyparquet@1.34.1 hyparquet-compressors@1.1.3
wasm-pack build js --profile wasm-release --target nodejs --out-dir pkg-node --out-name terrio
for m in cog zarr geoparquet; do
  wasm-pack build js/$m --profile wasm-release --target nodejs --out-dir ../pkg-node/$m --out-name terrio --no-pack
done
node js/build.mjs   # the threads and memory64 builds, needing the nightly Rust it names; js/pkg
python scripts/perf_matrix.py run --format zarr --js --js-web   # --js-web: threads and memory64 (Node.js 24 or later)
```

### Rust API

`--rust PROGRAM` adds a third tool to the `geotiff`, `zarr`, `geoparquet` and `warped-vrt` cases: the same reads
through terrio's Rust API, without Python, so a case gives terrio's Python time over its Rust time
(`rust_ratio`) beside terrio's time over GDAL's. PROGRAM is the `perf_matrix_reader` example,
built as the extension module is (release profile, default features):

```sh
cargo build --release -p terrio --example perf_matrix_reader
python scripts/perf_matrix.py run --format geotiff --rust target/release/examples/perf_matrix_reader
```

The worker passes the program the case's items, the format's reads in order: a raster's windows
with `LazyRaster::read_window`, its decimation by 8 (`overview`) with `LazyRaster::read_resampled`
by nearest neighbour (as the Python reader's `out_shape` read), a Zarr band, a warped VRT's row of
windows (`windows`, their bands one after another, as the Python reader joins them); a GeoParquet file's
whole rows, columns and bboxes with `arrow::open_geoparquet`, and `where` with `ops::sql::query_path`
and `arrow::layer_to_arrow` (as `terrio.sql`). The program opens and reads the warm-up file (its
`init`, from the program's start, so without the process start and library loading that terrio's
`init` includes as the module's import), then waits while the worker evicts a cold fixture and marks
where the case's HTTP requests begin, then reads the case as the other tools do: one handle, or with
`threadsN` a handle per thread opened in the thread. Its times, bytes read (`rchar`, block-device
bytes for cold reads) and peak memory (`VmHWM`) are its own, measured before it sends the values;
the worker sums and hashes those values (`.npy` arrays, Arrow IPC streams) as terrio's and GDAL's, so
a Rust read whose values differ from GDAL's makes the case's `values` differ, as a base build's
does. The report's section gives the geometric means of `rust_ratio` by source and access pattern,
the cases where the Python module is 10% or more slower, the remote reads in one thread whose bytes
or requests differ from the Python module's (none expected: both run the same reader), and the
Rust API's failures, which drop only its ratio.

The difference is what Python adds to a read, and what its process does besides: the module's
per-call work, NumPy and PyArrow (and what they load on first use), and the extension module's
allocator, which advises transparent huge pages for buffers of 4 MiB and more (the program declares
the same `terrio::HugePageAllocator` on Linux, as the `terrio` command does; before 10 December 2026
it used the system allocator). Peak memory compares a Python process (interpreter, NumPy, PyArrow)
with a small native one. Not covered: the other formats, `geotiff-real` and `geoparquet-real`'s own
reads, and `--memory-max`, under which the worker's copy of the values would count against the
program's cap. Linux only (`/proc`).

A first run on 3 December 2026 (i9-14900K, load 1 to 10, three samples; times provisional) read
four GeoTIFF, three Zarr and two GeoParquet fixtures, 108 cases locally and over HTTP, and a few
cold and over S3 (one sample each). The Rust reads' values hashed as the Python module's in every
case, and as GDAL's wherever terrio's did; the remote reads in one thread transferred the same
bytes in the same requests. Over HTTP the module cost nothing measurable (geometric means x1.00
GeoTIFF and Zarr, x1.03 GeoParquet; S3 x1.00 to x1.08 but `where`). Locally its reads first looked
1.8 times slower, but that was the environment: after `import numpy` (conda-forge's, with OpenBLAS)
the process had 32 threads, and with `OMP_NUM_THREADS=1` or `OPENBLAS_NUM_THREADS=1` it had 5 and
a fresh worker's first window read took 3 ms instead of 3 to 20. With both set to 1 in the run's
environment, local GeoTIFF reads took the Rust time (x0.98 over 24 cases), the Rust times did not
change, and GDAL's, whose bindings import NumPy too, fell (terrio over GDAL x1.41 before, x1.26
after): `run` now sets both to 1 for its workers. A value exported in the environment
overrides that default. Anyone timing outside `run`, with an ad hoc script, should set
`OMP_NUM_THREADS=1` and `OPENBLAS_NUM_THREADS=1` too. The four Zarr Zstandard stores' single
`window` reads took x1.03 to x2.56 GDAL's time before and x0.58 to x0.81 after, and their whole
reads x0.81 to x1.44 before and x0.64 to x0.82 after (load 18 to 21, 7 samples; provisional).
Results from before this change are not comparable with later ones for local multi-thread reads:
it changes both tools' baselines. In one process, a repeated window read through `terrio.rio`
or `terrio.open_raster` costs 0.02 to 0.2 ms besides the reader. GeoParquet's `where` took 1.2 to
2.6 times the Rust time, but the first `pyarrow.table()` of a process imports pandas (about 110 ms
here); a second `pyarrow.table(terrio.sql(...))` took 57 ms against the Rust read's 68. A `where`
case now warms up with its own read, so that import and the first SQL query fall in `init`, not in
the read (8 million polygons, 4,000 rows: read 1.10 → 0.88 s, `init` 9 → 182 ms, medians of 6). Whole Zarr
arrays took 0.49 to 0.77 times the Rust time in Python: for `v2_blosc_lz4_shuffle` (25 against
51 ms), with transparent huge pages disabled for the Python process it took the Rust time (49 to
51 ms), so there a Rust caller of `LazyRaster` gets slower page faults under the `madvise`
setting; whole GeoTIFF reads showed no such gain (x0.91 to x1.12).

The program's own allocator choice was then measured (10 December 2026, load 8 to 17, local reads,
`OMP_NUM_THREADS=1`, medians over runs of 3 samples each: 4 runs of whole Zarr reads, 2 of Zarr
windows, 3 of GeoTIFF; times provisional). With the system allocator, whole Zarr reads took x1.56 GDAL's time (geometric mean of 16 fixtures, x1.12 to x2.33)
and with `HugePageAllocator` x1.13 (x0.92 to x1.49), the program's time x0.72 of the system
allocator's (x0.56 to x0.84); the minor page faults of a whole read of a 50 to 65 MB array fell from
about 61,000 to 30,000 (108,000 to 46,000 for `v3_zstd_f64`), against about 1,000 to 2,000 for
GDAL's, whose NumPy buffer is advised too. Window and band reads of Zarr, and the GeoTIFF reads
(geometric mean x0.97 of the system allocator's time over 20 cases of 5 fixtures; faults of a whole
read 30,000 to 55,000 down to 19,000 to 40,000 for floats and 16-bit, 9,800 to 6,200 for `u8_none`),
showed no consistent difference.

### Real data

The `geotiff-real`, `geoparquet-real` and `osm` formats read public files, and COGs GDAL makes from one
of them, from a local path and over the HTTP server, and two of them from their public AWS buckets
on request (`--source s3-public`, below). `geotiff-real` and `geoparquet-real` are read
as the GeoTIFF and GeoParquet fixtures are, with the same access patterns and values check; `osm`
has its own, below. `fixtures` downloads each file once into
the format's fixture directory and keeps it only when its size and SHA-256 are the ones pinned in
the script (`DOWNLOADS`), as it checks a file already there; a file that changed upstream stops
the command. About 420 MB in all:

| Fixture | File | What it exercises |
|---|---|---|
| `s2_b04_nodata` | Sentinel-2 L2A band B04 of tile 31UER, 30 July 2024 (`sentinel-cogs` on AWS Open Data), 87 MB | a 10980 × 10980 UInt16 COG, DEFLATE with predictor 2, 1024-pixel tiles, nodata 0 over the 60% of the tile outside the swath |
| `s2_b04_sparse` | made from `s2_b04_nodata` by GDAL's COG driver with `SPARSE_OK=TRUE` and 512-pixel tiles | a sparse COG: the tiles holding only nodata are left out of the file (36 of the 64 tiles the 16 windows touch) |
| `s2_b04_mask` | made from `s2_b04_nodata` by GDAL's COG driver with `-mask mask,1 -a_nodata none` and 512-pixel tiles | an internal mask band in place of nodata, with its overviews |
| `dem_i16_big_endian` | USGS 30 m DEM `m30dem.tif` of the GeoTIFF samples on download.osgeo.org, 5.5 MB | big-endian Int16, uncompressed, one-row strips, 1479 × 1863 (not square), no nodata, no overviews |
| `buildings_est` | Estonia's buildings of the Google-Microsoft Open Buildings by VIDA (Source Cooperative), 101 MB | GeoParquet 1.1, 737,334 WKB polygons in WGS 84, all with `bf_source` "microsoft", Snappy, row groups of 5,000 rows clustered in space, a covering bbox column |
| `liechtenstein`, `luxembourg` | Geofabrik's OpenStreetMap extracts of 1 January 2026 (`liechtenstein-260101.osm.pbf`, `luxembourg-260101.osm.pbf`), 3 MB and 46 MB | PBF sorted by type then id, zlib blobs; GDAL cannot write PBF, and the dated files stay published where `-latest` changes daily |

`s2_b04_sparse` and `s2_b04_mask` are derived, not downloaded: GDAL makes them in `fixtures`, so
their bytes depend on the GDAL version. Their source is pinned. The `masks` access reads every
band's mask: terrio's `read_masks` against GDAL's `GetMaskBand`, 255 for valid pixels and 0 for the
others. Its `need` is the mask band's blocks, the pixel blocks of a mask derived from nodata, or
nothing for an all-valid mask (the DEM). A non-square raster's windows lie in the square of its
shorter side; its whole and decimated reads cover all of it. The GeoParquet boxes are 1% of the
file's extent, the two columns are `area_in_meters` and `bf_source`, the filter is
`area_in_meters < 5.2` (1% of the rows; every row group holds smaller buildings, so statistics prune none), and the
sum checked is that of `area_in_meters`. `/perf-matrix` runs these formats only by name, so that a
run with no format downloads nothing.

`--source s3-public`, on request, reads the two downloads that are objects of public AWS buckets
(region `us-west-2`) from AWS S3 itself, through each tool's S3 client: terrio's
`s3://` reader and GDAL's `/vsis3/`, over HTTPS, unsigned (`AWS_NO_SIGN_REQUEST=YES`). Its samples
run without any `AWS_` variable of the user's (keys, session token, profile, endpoint) and without
their AWS configuration, credentials and GDAL configuration files. `s2_b04_nodata` is
`s3://sentinel-cogs/sentinel-s2-l2a-cogs/31/U/ER/2024/7/S2B_31UER_20240730_0_L2A/B04.tif`, which
both clients address virtual-hosted; `buildings_est` is
`s3://us-west-2.opendata.source.coop/vida/google-microsoft-open-buildings/geoparquet/by_country/country_iso=EST/EST.parquet`,
whose bucket name has dots, so both address it path-style. The other fixtures are in no bucket and
are skipped. The objects are the ones `fixtures` downloads and pins by size and SHA-256 (the bucket
objects' own SHA-256 equalled the pins on 3 December 2026), and `fixtures` must have run: the
local copy gives the metadata and the warm-up file. Before a fixture's samples, the
runner checks with an unsigned `HEAD` that the object still has its pinned size and `ETag`; an
object whose size or `ETag` differs, or that cannot be reached, is that case's error. Values are compared as for the other sources.

The harness's server sees none of these requests, so it counts no request rounds, and
`--latency-ms` and `--bandwidth-mbps` do not apply: the link is the machine's own. Each tool counts
its own requests and the bytes of their response bodies, from process start (the warm-up reads the
local file): terrio's `network_stats` and GDAL's network statistics
(`CPL_VSIL_NETWORK_STATS_ENABLED=YES`). Against the emulated bucket (`--source s3`) both counters
gave the server's bytes, and terrio's its requests; GDAL 3.13.3's counted 17 requests where the
server logged 25 for `windows16`: its `AdviseRead` prefetch counted 10 of the 18 requests it sent.
GDAL's request counts here are a lower bound. Each sample's process opens its
connections in its timed open: DNS, TLS and the first round trips to the region are part of both
tools' times. The times depend on the machine's link and its distance to `us-west-2`, and vary
from run to run: treat them as provisional, with their spread over runs.

In the author's three runs on 3 December 2026 (terrio built in release mode from main at
813d6c73, GDAL 3.13.3, 4 threads, an i9-14900K desktop whose TCP connection to `us-west-2` took
about 170 ms with DNS, three samples per run, one-minute load 0.7–6.5 at the start of a run),
every case read values identical to GDAL's, and each tool's request and byte counts were the same
in every run. The times are the range of the three runs' medians:

| Case | terrio | GDAL | terrio / GDAL | Requests, terrio / GDAL | KiB, terrio / GDAL (need) |
|---|---|---|---|---|---|
| `s2_b04_nodata` `window` | 0.92–1.01 s | 0.80–0.81 s | 1.14–1.25 | 2 / 2 | 80 / 32 (2) |
| `s2_b04_nodata` `windows16` | 7.5–9.9 s | 9.5–11.5 s | 0.80–1.03 | 23 / 17 | 16,976 / 15,892 (15,796) |
| `s2_b04_nodata` `overview` | 1.59–1.62 s | 1.60–1.64 s | 0.99–1.00 | 2 / 2 | 1,232 / 1,152 (1,122) |
| `s2_b04_nodata` `full` | 4.7–17.3 s | 7.8–9.1 s | 0.56–1.90 | 9 / 2 | 62,680 / 62,630 (62,614) |
| `buildings_est` `bbox` | 3.6–5.3 s | 4.0–6.2 s | 0.76–1.05 | 27 / 8 | 8,877 / 8,669 (8,572) |
| `buildings_est` `bbox16` | 13.3–13.4 s | 15.8–17.8 s | 0.75–0.84 | 133 / 41 | 44,013 / 54,429 (43,220) |
| `buildings_est` `full` | 20.0–23.7 s | 12.4–13.4 s | 1.49–1.91 | 79 / 11 | 97,117 / 98,747 (98,201) |
| `buildings_est` `where` | 26.1–29.6 s | 11.5–14.3 s | 1.90–2.40 | 237 / 11 | 112,669 / 98,747 (98,201) |

The table covers four reads of each file. The threaded reads (`threads1` to `threads8`), `masks`
and `columns` ran in one quick run of an earlier build only, with identical values; their times
swung further (GeoParquet `threads8` x0.13, GDAL taking 41 s there against 12–17 s at 2 and 4
threads). The counts equal those the server logged for the same reads from the emulated bucket
(`--source s3`, one quick run), but for GDAL's `windows16`, where the server logged 25. `window`,
the GeoParquet `full` and `where` are slower than GDAL in every run, `bbox16` faster, `overview`
within 1%; the other ratios cross 1. Against the harness's server at 20 ms (`--source s3` and
`http`, one quick run each), the same reads took x0.68 (`window`), x0.89–0.93 (GeoParquet `full`)
and x1.59–1.69 (`where`) GDAL's time. A `window` read takes 80 KiB in two requests where GDAL takes
32 KiB. A whole GeoParquet read takes 79 requests in 14 rounds where GDAL takes 11 in 11 (rounds
counted by the harness's server in the emulated `--source s3` run, as it sees none of the public
requests), and over this link moves 34–40 Mbit/s where GDAL moves 60–65.
The `where` read (`area_in_meters < 5.2`, which no row group's statistics exclude) sends 237
requests for 1.14 times the file's bytes, against GDAL's 11 requests for the file once, on every
source.

Both tools read the OSM extracts into the five layers of GDAL's OSM driver with its default
`osmconf.ini` (`points`, `lines`, `multipolygons`, `multilinestrings`, `other_relations`), one layer
a process: terrio through `open_stream` (`open_vector` for `eager`), GDAL through pyogrio's
`read_arrow`. The sum checked is that of the `osm_id` and `osm_way_id` values; `columns` reads
`name` and `highway` of `lines`, neither id, so only its row count is checked. A PBF file has no
index, and neither tool filters it by bbox; a read counts the whole file as needed, an upper bound:
the extracts are sorted, nodes then ways then relations, so `points` needs only the node blocks (54%
of Luxembourg) and `lines` the nodes and ways (97%). The warm-up file is GDAL's
`autotest/ogr/data/osm/test.pbf` (v3.13.3). In the author's run, every layer but `multipolygons` was
identical to GDAL's; in `multipolygons` (and `eager`), the same rows and attributes, and 39 of
Liechtenstein's 24,070 geometries with their rings in another order or orientation (equal once
normalized), so those cases match by sum and count only. terrio decodes what the layer read needs:
the nodes for `points`, the nodes and ways for `lines`, and for the other layers all nodes and ways,
plus their relations. On Luxembourg, in one sample, its `points` read took 0.5 times GDAL's time and
0.8 times its peak memory, and read the file once. The layers built from relations
(`multilinestrings`, `multipolygons`, `other_relations`) are handed out through `open_stream` as
their relations are built, not held whole; `multipolygons` also reads back the candidate areas it
spills to a temporary file (43 MB). On Luxembourg, in five samples, the streamed `multipolygons` read
peaked at 469-490 MB, against 870 MB for `eager` (`open_vector`), which still holds the layer whole,
and GDAL's 556 MB. Its first batch comes only after the pass over the nodes and ways (0.4 s of a
0.9 s read), not from the start of the file. Not measured: unsorted PBF
files (terrio reads them by another path), OSM XML, LZ4 or Zstandard blobs, and other `osmconf.ini`
configurations.

```sh
# The same environment as above, with terrio's Python module built in release mode, pyogrio and
# PyArrow (GeoParquet) and zarr-python 3 (Zarr fixtures).
(cd python && maturin develop --release)
python scripts/perf_matrix.py fixtures --format geotiff      # 0.9 GB in ~/.cache/terrio-bench/matrix
python scripts/perf_matrix.py run --format geotiff           # every case; 50 to 100 minutes per format
python scripts/perf_matrix.py fixtures --format zarr
python scripts/perf_matrix.py run --format zarr --only shard --access window --quick
python scripts/perf_matrix.py run --format geotiff-write      # the GeoTIFF fixtures, written
python scripts/perf_matrix.py run --format zarr-write         # the same, as Zarr v2 and v3
python scripts/perf_matrix.py fixtures --format zarr-convert
python scripts/perf_matrix.py run --format zarr-convert       # Zarr stores, to stores of other chunks
python scripts/perf_matrix.py fixtures --format geoparquet-write
python scripts/perf_matrix.py run --format geoparquet-write   # the GeoParquet fixtures, written
python scripts/perf_matrix.py run --format flatgeobuf-write   # the same, as FlatGeobuf
python scripts/perf_matrix.py run --format warp              # operations, on the GeoTIFF fixtures
python scripts/perf_matrix.py run --format terrain --access slope slope_t1
python scripts/perf_matrix.py fixtures --format vectorize    # the GeoTIFF fixtures and the class map
python scripts/perf_matrix.py run --format vectorize --access contour
python scripts/perf_matrix.py fixtures --format vector-ops   # the FlatGeobuf fixtures
python scripts/perf_matrix.py run --format vector-ops --access clip
python scripts/perf_matrix.py run --format cli             # commands, on the GeoTIFF fixtures
python scripts/perf_matrix.py run --format cli-vector      # a command, on the FlatGeobuf fixtures
cargo build --release -p terrio-cli                        # then the same with terrio's binary too:
python scripts/perf_matrix.py run --format cli --terrio-bin target/release/terrio
python scripts/perf_matrix.py run --format mcp             # the same commands as MCP tool calls

python scripts/perf_matrix.py fixtures --format rasterize    # the FlatGeobuf fixtures
python scripts/perf_matrix.py run --format rasterize
python scripts/perf_matrix.py fixtures --format zonal        # the GeoTIFF fixtures and the zones
python scripts/perf_matrix.py run --format zonal
python scripts/perf_matrix.py fixtures --format geotiff-real # 93 MB downloaded, 174 MB made from it
python scripts/perf_matrix.py run --format geotiff-real --quick
python scripts/perf_matrix.py run --format geoparquet-real --source s3-public  # from AWS S3, unsigned
python scripts/perf_matrix.py fixtures --format geotiff-large # 2.1 GB
python scripts/perf_matrix.py run --format geotiff-large --memory-max 256  # MiB
python scripts/perf_matrix.py fixtures --format zarr-large   # 3.5 GB
python scripts/perf_matrix.py fixtures --format geoparquet-large # 1.9 GB, and geoparquet's sources
python scripts/perf_matrix.py run --format geoparquet-large --memory-max 256
# `run` prints its results file path; report summarizes one again:
python scripts/perf_matrix.py report "$HOME/.cache/terrio-bench/matrix/geotiff/results-20261124-120000.jsonl"
# I/O counts of the COUNT_CASES HTTP reads, terrio alone, against another build:
python scripts/perf_matrix.py counts --out "$HOME/.cache/terrio-bench/counts-1" --base "$HOME/.cache/terrio-bench/terrio-main"
# Run the matrix's regression tests:
python -m pytest -q scripts/tests/test_perf_matrix.py
```

Fixture names identify fixed specifications. Use an empty fixture directory after changing a
specification or fixture generation code, since existing files are reused by name.

The threaded reads, `threads1` to `threads8`, open one handle in each of N threads, which read
every Nth of the 16 windows or bboxes; opening is timed as part of the read. The report's thread
scaling section gives each tool's time with one thread divided by its time with N, per source, over
the cases measured with both. `--access threads4` selects one thread count, as before. These counts
are reading threads: the libraries' own pools stay at `--threads` for every access, so `threads1`
is one reading thread, not a single-threaded process; `--threads 1` measures that.

`--threads` sets `RAYON_NUM_THREADS` and `GDAL_NUM_THREADS` (4 by default), `--latency-ms` the
simulated round-trip time, `--samples` the samples per tool, and `--quick` takes one. A read that
takes longer than `--timeout` seconds (120) is reported as a timeout and not repeated. `run`
refuses to start on battery power (`--allow-battery` to override) and writes each run to a new
file whose first line describes the machine: CPU, CPUs and CPU quota, memory, OS, power, load
and library versions. Both ratios and absolute times depend on the machine: compare builds in
the same session. `report` warns when combined result files record different machines.

`--bandwidth-mbps N` limits the HTTP source, and `--source s3`, which the same server answers, to N
megabits per second (unlimited by default). The limit is one link shared by every connection of a
read, as a network link is: a tool that opens more connections divides the same bandwidth rather
than gaining a budget per connection. Response bodies queue on the link in 64 KiB pieces after
`--latency-ms`; headers and S3 bucket listings are not counted. A run without an HTTP or S3 source
records no limit. The Python server itself reaches about 95% of a 1 Gbit/s limit and 75–81% of a 4
Gbit/s one on a desktop, with one connection or four. The results' first line records the limit, the
report prints it with the machine, and it warns when combined files mix limits.

`--memory-max MiB` runs each worker in its own cgroup capped at that many MiB without swap
(`systemd-run --user --scope -p MemoryMax=… -p MemorySwapMax=0`, with
`--expand-environment=no` where systemd has it; Linux with cgroup v2 and a user systemd
manager; local runs only, not set up on GitHub's runners). Past the cap the kernel kills the
worker, reported as `SIGKILL under --memory-max 256 MiB` for a 256 MiB cap. Without
`--memory-max`, `geotiff-large`, `zarr-large` and `geoparquet-large` run uncapped with a
warning. The cap holds a process's anonymous memory and the page cache it newly reads or
writes, which the kernel reclaims rather than kills for; library and fixture pages already
cached by another process are charged elsewhere, so the
peak resident memory the report shows can exceed the cap: a window read of `geotiff-large`
reports 86 MB under a 64 MiB cap, and a 40 MiB cap kills a 16-window read (the report's MB are
MiB). With a cap, terrio and GDAL get one block cache budget, `GDAL_CACHEMAX` and
`TERRIO_CACHEMAX` set to 5% of the cap in bytes in place of 512 MiB (GDAL's default share of the
memory it sees; `--gdal-allcpus`'s worker gets the same budget, not GDAL's default, which a GDAL
configuration file can set). The remote cache budget (64 MiB by default, see above) is not part of
that share and fills only on HTTP and S3 reads: a capped run of a remote source needs room for it
beside the cap's block cache, and `run` warns when the two take more than half the cap.
`run` refuses `--memory-max` for the writes, operations, CLI and MCP formats, whose workers compare
their output with GDAL's: the cap would count the comparison against terrio. The
cap is rounded down to whole pages, and before it opens its results file `run` checks that the
worker's cgroup has the cap and no swap: `memory.swap.max` 0, or no such file and no active
swap on the machine. It refuses a cap above a parent cgroup's `memory.max`, which would cap the
workers lower. `geotiff-large`, `zarr-large` and `geoparquet-large` are run on request only: a
changed file never selects them, as they need their 1.7–2.1 GB fixtures and are meant to run with
`--memory-max`.

`geotiff-large` measures the peak memory and time of reads of a file several times the cap
(figures below: terrio 0.10.0 unless stated, GDAL 3.13.3). Its reads of bounded outputs (windows, threads, decimated; local and HTTP) peak on a desktop at
86–174 MB for terrio and 86–192 MB for GDAL uncapped (`GDAL_CACHEMAX=512`), and at 86–171 MB and
86–174 MB under a 256 MiB cap (a 12.8 MiB cache), at the same times except the single local
`window` read, which is often slower capped for both tools but noisy: 8.7–9.0 ms (terrio) and
5.1–9.0 ms (GDAL) in two uncapped runs, 8.9–14.1 ms and 6.4–11.3 ms in seven capped ones.
`translate` copies the whole file to a tiled DEFLATE GeoTIFF (local or cold; an HTTP or S3
source skips it, with a line saying so), which fits under a cap only if the copy streams. GDAL writes
the reference copy once, untimed and uncapped, and keeps it beside the fixture
(`_<fixture>.translate-<key>.tif`, 1.8 GB) for later cases and runs; a changed fixture, options or
GDAL version writes a new one beside it, and the old ones, which another run may still compare
with, stay until removed by hand; after each terrio sample the
runner compares terrio's copy with it as the GeoTIFF writes are (grid, georeferencing, CRS,
types, colour interpretation, mask flags, nodata, every pixel), a row of tiles at a time, in a fresh process outside the cap,
within 900 s or `--timeout` if longer. As the
reference does not come from GDAL's samples, a case where one tool fails still reports the other's
time and peak, and terrio's comparison, beside the error. Uncapped,
terrio's `convert` took 7.4–7.7 s at a 3,833–3,836 MB peak and GDAL's `gdal.Translate` 6.8–8.0 s
at 646–649 MB, with identical pixels, in three runs (cold: 7.4 and 7.1 s); 0.11.0 peaks the same (3,842 MB) and, timed in one
session with 0.10.0 at a load of 12, takes 9.3 s against 0.10.0's 9.7 s. Under a 256 or 512 MiB
cap terrio refuses the copy (`ResourceLimitError`: it allocates the whole 2 GiB raster; 0.11.0 too, under 512 MiB). GDAL
copies it under 512 MiB (13–16 s at 134–138 MB, five runs) and under 256 MiB in one of six runs
(15 s at 117 MB); the other five were killed under the 256 MiB cap. A bare `gdal.Translate` under the same 256 MiB cap
was never killed in four runs, at 64 MiB of anonymous memory and up to 40 MiB of dirty pages:
the harness's worker (Python, numpy, the harness itself) adds the rest.

`zarr-large` and `geoparquet-large` measure the same on a Zarr array and a GeoParquet file (terrio
0.13.1, GDAL 3.13.3, one run of three samples per setting at loads of 3.6–13.5; times provisional).
Under a 256 MiB cap, `zarr-large`'s window and threaded reads peak at 82–138 MB for terrio and
94–165 MB for GDAL, locally and over HTTP, values exact (82–142 and 95–177 MB uncapped). Under the
cap GDAL fails eight of the twelve reads of the store of plain chunks (`windows16` and `threads1` to
`threads4`, local and HTTP): "CACHE_SIZE=… is not big enough to cache all needed tiles", with its
12.8 MiB block cache. Its `translate` copies the array to `geotiff-large`'s tiled DEFLATE GeoTIFF.
Uncapped, terrio's `convert` took 7.1–7.5 s at 3,840 MB (it reads the whole array), GDAL 6.4 s at
188 MB from the chunks and 7.1 s at 3,206 MB from the shards, with identical pixels (1,073,741,824
values). A known difference, tracked in #1278: terrio gives its copy of the ungeoreferenced store a
geotransform, (0, 1, 0, 65536, 0, -1) (its origin at twice the height), where GDAL writes none, so
the comparison reports a geotransform mismatch. Under a 512 MiB cap terrio refuses both copies (`ResourceLimitError`: a window of the
whole 2 GiB array), and GDAL copies the chunks in 11.8 s at 130 MB and is killed on the shards;
under 256 MiB GDAL is killed on both.

`geoparquet-large`'s reads return about as many rows as GeoParquet's: 3,941 polygons in a bbox,
64,694 in 16, and 3,996 rows for `where`, which reads every row group of the 1.9 GB file. Peak
memory is the worker's peak resident set (MiB, `VmHWM`), which includes about 60-80 MiB of mapped
libraries that a cgroup reclaims; bytes read are MB. Uncapped, terrio peaks at 150-252 MiB locally
and 186-437 MiB over HTTP (437 at `threads8`), GDAL at 434-6,155 MiB and 544-6,281 MiB (`where`
the highest). Under a 256 MiB cap GDAL is killed in every case. terrio completes every local case
(149-253 MiB) and, over HTTP, `bbox`, `where`, the 16 bboxes through one handle and `threads1`
(186-323 MiB, which is below the cap as the cgroup counts it); it is killed over HTTP on
`threads2`, `threads4` and `threads8` (342-437 MiB uncapped, against the local reads' 236-252).
The build before was killed on all five 16-bbox cases over HTTP (342-702 MiB uncapped). A bbox
read of a file larger than the HTTP cache (64 MiB by default) fetches the data pages that hold its
rows, as the local read reads them, not whole column chunks: the 16 bboxes read 262 MB over HTTP
(207 requests) and 323 MB locally, where whole chunks read 490 MB (258 requests) over HTTP. A file
the cache holds is read by whole chunks as before, which later bboxes of its row groups find in the
cache: fetching their pages instead took 1.0 s instead of 0.57 s for the 16 bboxes of a 54 MB
file. The memory of each decoded window goes back to the system when it is done. terrio's 16
bboxes return one polygon more than GDAL's: its covering bbox (float32, rounded outward) meets
the box, its geometry does not, and GDAL tests the geometry.

`--base DIR` times a second terrio build in the same run, each case alternating this build, the
base and GDAL: the report then lists the cases 10% or more slower or faster than the base. Install
the base's wheel with `pip install --no-deps --target DIR terrio-*.whl`.

`--gdal-allcpus` times GDAL a second time in each case, with its default `GDAL_CACHEMAX` (under
`--memory-max`, the capped budget) and `GDAL_NUM_THREADS=ALL_CPUS`, so the comparison does not
rest on one GDAL tuning; the other settings above stay. Each case then also gives terrio's time over GDAL's in that configuration, and the
report gives the geometric means of both ratios by source and access pattern, and the cases where
terrio is faster than GDAL in one configuration only. A failure in that configuration, or read
values that differ from GDAL's first configuration (for operations, a different pixel or feature
count), drops only its ratio; GDAL's outputs of operations and writes are otherwise not compared
between configurations. The operations and writes that run with one thread (`_t1`,
`cog_threads1`, `v2_threads1`)
set `GDAL_NUM_THREADS=1` in both configurations, so only the cache size differs there; the `threads1`
reads keep `ALL_CPUS`.

`counts --out DIR [--base DIR]` reads the representative cases of `COUNT_CASES` over HTTP (GeoTIFF,
Zarr, GeoParquet, FlatGeobuf, GeoPackage and Shapefile) with terrio alone, one sample each and one
thread in its pools, and prints the bytes the server sent and the requests each read made, against
the base's when `--base` is given, in plain columns. It marks a case DIFFERS when its bytes or
requests differ from the base's, VALUES DIFFER when the values read do (their count, sum or
digest), and not compared when either build failed, with the error listed; it exits 1 when no case
was compared. These counts repeated exactly over three runs: terrio still sends up to eight range
requests at once on its own threads, but each fetch plans its requests before sending them, so
which thread sends one changes when it ends, not what is fetched. They compare across builds where
timings cannot: a read that fetches a range twice shows up whatever the runner's load. Request
rounds are left out, as they vary with how those concurrent requests overlap in time; so are local
reads, whose `rchar` also counts other files (procfs) and varied by up to 8 KiB between runs, and
the threaded reads, whose bytes and requests vary with which reading thread fetches a shared block
first. It needs the cases' fixtures (`fixtures --format` of each format) and, for each case's
needed bytes, GDAL's Python bindings and PyArrow: it times no GDAL reads, but the needed bytes
open each fixture with GDAL, untimed. On a pull request, a maintainer's `/perf-matrix counts`
runs it against the base branch's build and posts the table (not part of the no-argument run);
as the workflow runs the base branch's harness, the command works once this harness is on the
base branch.

On a pull request, a maintainer's comment `/perf-matrix` runs the matrix on a GitHub runner
(`.github/workflows/perf-matrix.yml`): the pull request's terrio, its base branch's and GDAL
3.13.3, with the base branch's harness, and posts the report. With no arguments it runs every
format but the vector writes, `vector-ops`, `mcp`, `mcp-vector`, `warped-vrt` and the real-data formats (`geotiff-real`, `geoparquet-real`,
`osm`) with one sample per tool
(`geotiff-large`, `zarr-large` and `geoparquet-large` are meant to run locally, with
`--memory-max`, and `xarray-reproject` and `stac-cube` need more packages: the workflow does not offer them);
`/perf-matrix geoparquet --only geoarrow` runs one format with the options of `run`; options
alone (`/perf-matrix --samples 5`) run the read formats except the real-data ones and `warped-vrt`;
`/perf-matrix warp`, `/perf-matrix terrain`, `/perf-matrix rasterize`, `/perf-matrix zonal`,
`/perf-matrix vectorize` and `/perf-matrix vector-ops` time the operations, `/perf-matrix cli`
and `/perf-matrix cli-vector` the commands, `/perf-matrix mcp` and `/perf-matrix mcp-vector` the
commands as MCP tool calls.
Runner timings vary more than a quiet desktop's, but each comparison is made within one run on
one runner. The Actions tab runs the same workflow for a pull request
number. Each format runs in its own job, in parallel.

Run this workflow only on code you would build yourself. Pull request build scripts share the
measurement job's workspace and environment, so they can influence the harness, fixtures,
base build and GDAL reference as well as their own build. The posted measurements are not an
independent security check of pull request code.

`perf_matrix.py touched` reads changed file paths on standard input and prints the formats whose
reads or writes go through them (`PATHS` in the script; shared I/O files and `Cargo.lock` count
for every format).

## GeoZarr pyramid writers

`scripts/benchmark_geozarr_pyramids.py` writes the same rasters as GeoZarr multiscale pyramids with
terrio, GDAL's Zarr driver and the Python writers terrazarr, topozarr and eopf-geozarr, and
reports what each cost and what each store holds. The inputs are one Zarr v3 store for each case, made
from public data and read by every writer: a Copernicus DEM mosaic (`dem`, 16384² Float32 by
default; `--dtype float64` and `--size` choose another) and four 10 m bands of a Sentinel-2 L2A
scene (`s2`, 4 × 10980² UInt16, nodata 0; its size is 10980 by default and at most). Each writer is
asked for the same chunks (512²), Blosc with Zstandard level 3, average resampling and levels down
to a larger side of at least 256 pixels. terrio, GDAL, terrazarr (`--compressor zstd --clevel 3`),
topozarr and `xarray-base` take the codec. eopf-geozarr's converter has no codec argument, but its
built-in one is the same (Blosc, Zstandard level 3, byte shuffle); it has no resampling argument
either, so `--resampling nearest` is not applied to it and its check compares with the average. It
runs without shards (`enable_sharding=False`: the benchmark has no sharded eopf-geozarr writer).
terrazarr's command line has no minimum level size.
The report lists the levels, chunk, shard and codec each store has, and flags a level count or a
level that is not half of the one above.

```sh
python scripts/benchmark_geozarr_pyramids.py fixtures --dir DIR --case dem --size 16384
python scripts/benchmark_geozarr_pyramids.py fixtures --dir DIR --case s2 --size 10980
python scripts/benchmark_geozarr_pyramids.py run --dir DIR --case dem --size 16384 \
  --threads 4 --rounds 8 --memory-limit 12G --python /path/to/venv/bin/python --gdal-bin /path/to/gdal/bin
python scripts/benchmark_geozarr_pyramids.py report DIR/results.jsonl
python -m pytest -q scripts/tests/test_benchmark_geozarr_pyramids.py
```

`fixtures` needs GDAL's command-line tools and, in the interpreter that runs the script, NumPy,
zarr-python 3, xarray, Dask and rioxarray (it writes each store beside its final name and renames it
when complete). `--memory-limit` needs `systemd-run --user` and cgroup v2; a writer is reported as
having hit the cap only when the journal of the scope records a kill by the OOM killer (systemd's
wording differs between versions; the script matches the ones seen in 257 and 262), and otherwise as
killed with its exit status. `run` also needs, in that interpreter, NumPy and zarr-python
for the checks, and takes the interpreter's other packages from `--python`. `run` needs terrio's command-line binary
(`--terrio`, `TERRIO_BIN` or `target/release/terrio`); every other writer is optional and skipped
with the reason when its program or package is missing (`--python` names the interpreter that
imports terrazarr, topozarr, eopf-geozarr, xarray and zarr-python). The writers are `terrio`,
`terrio-shard` (SHARD_SIZE=4096), `terrio-levels` (MULTISCALES_LAYOUT=LEVEL_GROUPS),
`terrio-base` (no overviews, so the levels' cost is a difference of medians), `gdal` (`gdal_translate`
and `gdaladdo`, timed apart), `terrazarr`, `terrazarr-shard`, `topozarr`, `topozarr-shard`,
`eopf-geozarr` and `xarray-base` (`to_zarr` of the base level alone). The report ranks each writer
against the best of its kind, with shards or without. Runs of different sizes, types, thread counts or
resampling methods in one results file are reported in separate tables.

Each round runs every writer in a fresh process, pinned to `--threads` CPUs and thread settings,
in an order turned by one place each round. Time is wall time of the command, CPU time that of
the process tree, and memory the largest sum of the tree's proportional set size, read every
0.1 s (Linux; a shorter peak can be missed, and the sampler's reads of `/proc` take a little CPU from the writer). With `--memory-limit`, each writer runs in a systemd
scope with that cap, and a writer that reaches it is reported as such. Timings share the machine
with whatever else runs (`load` is recorded in each row); `--wait-idle rustc` waits for no
compiler. The versions of terrio, GDAL, terrazarr, topozarr, eopf-geozarr, xarray, zarr-python and Dask
(`not installed` for a missing one) are recorded in the results file, in a row of kind `env`, and
printed by `report`. The wall time of a phase ends when its process ends, not at the next memory sample.

The last round's store of each writer is checked once: its levels and layout from `zarr.json`
files, the base level against the input value for value, each overview against a 2×2 resampling,
done by the script, of the level above it in the same store: the mean of the valid pixels under each
output pixel, weighted by area as GDAL's average is (aligned pairs, the odd last row and column left
out, when a writer halves a size rounded down), with a tolerance of 1 for integers and 1e-5 relative
for floats, and the fraction of pixels exactly equal; for `--resampling nearest`, the pixel at the
top left or at the bottom right of each window (`floor(0.5 + i × src / dst)` where a size is rounded
up), whichever matches more. For every method, a window of the base level and the coarsest level are
read by `terrio translate`, `gdal_translate` and xarray, and compared with what zarr-python reads
(GDAL reads an array zarr-python refuses, a null `fill_value`, in place of it). The check holds the input and the base level in memory, outside `--memory-limit` (a peak of about 2.5 GiB for the 1 GiB DEM), so `run` refuses to check an input above 2 GiB, before timing anything, and asks for `--no-check`. Not checked: the GeoZarr attributes' values (the report lists which conventions
appear), and Zarr v2 stores.
