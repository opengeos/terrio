# Coming from GDAL

terrio's commands map onto GDAL's utilities, with GDAL's option names in kebab case.
The commands, their options and what the options mean come from GDAL's utilities, and
[GDAL's documentation](https://gdal.org/en/stable/programs/index.html) remains the fuller
reference for them; [Differences to know](#differences-to-know) lists where terrio departs from it.

| GDAL | terrio |
|---|---|
| `gdalinfo`, `ogrinfo -so` | `terrio info` |
| `gdalinfo -json -stats` | `terrio info --json --stats` |
| `gdal_translate` | `terrio translate`, or `terrio convert` for plain format changes |
| `gdalwarp` | `terrio warp` |
| `gdalbuildvrt` | `terrio mosaic ... out.vrt` |
| `gdal_merge.py` | `terrio mosaic ... out.tif` |
| `ogr2ogr` | `terrio convert` |
| `gdal_rasterize` | `terrio rasterize` |
| `gdal_polygonize.py` | `terrio polygonize` |
| `gdaldem` | `terrio dem` |
| `gdal_calc.py` | `terrio calc` (same arguments) |
| `gdal_proximity.py` | `terrio proximity` |
| `gdal_sieve.py` | `terrio sieve` |
| `gdalsrsinfo`, `gdaltransform` | `terrio crs` |
| `gdalinfo --formats`, `ogrinfo --formats` | `terrio formats` |
| `gdaladdo` | `terrio overviews` |
| `gdal_contour` | `terrio contour` |
| `gdal_fillnodata.py` | `terrio fill-nodata` |
| `gdal_grid` | `terrio vector-grid` |
| `gdal_viewshed` | `terrio viewshed` |
| `gdallocationinfo` | `terrio pixel-info` |
| `gdal2xyz.py` | `terrio xyz` |
| `nearblack` | `terrio nearblack` |
| `gdal_edit.py` | `terrio edit-raster` |
| `gdal_footprint` | `terrio footprint` |
| `gdal_pansharpen.py` | `terrio pansharpen` |
| `gdal_retile.py` | `terrio retile` |
| `gdal2tiles.py` | `terrio tile` |
| `gdalcompare.py` | `terrio compare` |
| `gdalenhance` | `terrio enhance` |
| `gdaltindex` | `terrio raster-index` |
| `ogrtindex` | `terrio vector-index` |
| `rgb2pct.py`, `pct2rgb.py`, `gdalattachpct.py` | `terrio rgb-to-palette`, `palette-to-rgb`, `attach-palette` |
| `gdal_create` | `terrio create-raster` |
| `gdalmdiminfo` | `terrio mdinfo` |
| `gdalmdimtranslate` | `terrio mdconvert`, `mdmosaic`, `mdread` |
| `gdalmanage` | `terrio dataset-files`, `dataset-copy`, `dataset-rename`, `dataset-delete` |
| `gdal vsi` | `terrio vsi` |
| `sozip` | `terrio vsi sozip` |
| `validate_cloud_optimized_geotiff.py` | `terrio validate-cog` |
| `gdal pipeline` | `terrio pipeline` |
| `ogrlineref` | `terrio lineref` |
| `ogrmerge.py` | `terrio concat` |
| `ogr_layer_algebra.py` | `terrio layer-algebra` |

## Options

| GDAL | terrio |
|---|---|
| `-of GTiff` / `-f GPKG` | `-f GTiff` / `-f GPKG` |
| `-co COMPRESS=DEFLATE -co TILED=YES -co BLOCKXSIZE=512` | `--compress DEFLATE --tile-size 512` |
| `-co BIGTIFF=YES` | `--bigtiff` |
| `-co BIGTIFF=NO`, `IF_NEEDED`, `IF_SAFER` | `--co BIGTIFF=NO`, `IF_NEEDED`, `IF_SAFER` |
| `-t_srs`, `-s_srs`, `-a_srs` | `--t-srs`, `--s-srs`, `--a-srs` |
| `-srcwin`, `-projwin`, `-projwin_srs` | `--srcwin`, `--projwin`, `--projwin-srs` |
| `-ot`, `-scale`, `-exponent`, `-outsize`, `-a_nodata`, `-a_ullr` | `--ot`, `--scale`, `--exponent`, `--outsize`, `--a-nodata`, `--a-ullr` |
| `-tr`, `-te`, `-te_srs`, `-ts`, `-tap`, `-r` | `--tr`, `--te`, `--te-srs`, `--ts`, `--tap`, `-r` |
| `-ovr` (`gdal_translate`, `gdalwarp`) | `--overview` (or `--ovr`) |
| `-srcnodata`, `-dstnodata`, `-srcalpha`, `-nosrcalpha`, `-dstalpha`, `-cutline`, `-crop_to_cutline`, `-et`, `-nomd` | `--srcnodata`, `--dstnodata`, `--srcalpha`, `--nosrcalpha`, `--dstalpha`, `--cutline`, `--crop-to-cutline`, `--et`, `--nomd` |
| `-where`, `-spat`, `-spat_srs`, `-select`, `-limit`, `-sql` | `--where`, `--spat`, `--spat-srs`, `--select`, `--limit`, `--sql` |
| `-nln`, `-nlt`, `-explodecollections`, `-append`, `-overwrite` | `--nln`, `--nlt`, `--explodecollections`, `--append`, `--overwrite` |
| `-oo`, `-lco` | `--oo`, `--lco` |
| `-burn`, `-a`, `-at`, `-add`, `-init` | `--burn`, `-a`, `--at`, `--add`, `--init` |
| `gdal_polygonize.py -8 -f GPKG in.tif out.gpkg layer field` | `terrio polygonize in.tif out.gpkg --8 --nln layer --field field` |
| `gdaldem hillshade -compute_edges -multidirectional -az -alt -s` | `terrio dem hillshade --compute-edges --multidirectional --az --alt -s` |
| `gdaldem color-relief -alpha -exact_color_entry -nearest_color_entry` | `terrio dem color-relief --alpha --exact-color-entry --nearest-color-entry` |
| `gdal_proximity.py -values -distunits -maxdist -use_input_nodata YES` | `terrio proximity --values --distunits --maxdist --use-input-nodata` |
| `gdal_sieve.py -st 10 -8 -nomask` | `terrio sieve --st 10 -8 --nomask` |

## Paths

GDAL's virtual file system prefixes work as they are: `/vsicurl/`, `/vsis3/`, `/vsigs/`,
`/vsiaz/` and `/vsizip/`, nested or not. `s3://`, `gs://` and `az://` URLs work too. Commands write
their outputs locally, except [GeoTIFFs and COGs](remote-data.md#writing-geotiffs-and-cogs),
[GeoParquet files](remote-data.md#writing-geoparquet-files) and [Zarr stores](remote-data.md#writing-zarr-stores), written to S3 and Azure too; [`terrio vsi`](cli.md#vsi) copies files to S3 or Azure.

## Differences to know

- terrio reads most raster formats whole into memory. GeoTIFF/COG, JPEG 2000, tile archives
  (PMTiles, MBTiles), local raw-layout rasters and remote SRTM tiles are read by window, Zarr by
  chunk, GRIB by band, and large vector layers and point clouds as streams. See
  [Formats](formats.md).
- `translate` and `warp` read a downsampled output from an overview as GDAL does (`--overview
  AUTO`, the default). `translate` reads full resolution to rescale. `gdal_translate` reads its
  output in swaths of rows (and blocks, for bands other than the first ones in order), each on its
  own: at their edges, its average, RMS and mode outputs can come from the next source pixel,
  where `terrio translate` reads the output at once, as rasterio does.
- `translate`, `warp` and `terrio.rio` handle rotated, south-up and mirrored geotransforms. As in
  GDAL, `translate` takes no `--projwin` or `--tr` for a rotated raster. The corners of `--projwin`
  are those of the window's first and last pixels, so they run from south to north on a south-up
  raster and from east to west on a mirrored one, whose x resolution is negative (`--tr -60 60`).
  With `--projwin-srs`, the window's bounds are placed along the raster's axes, where GDAL refuses
  every window of a south-up or mirrored raster.
- GeoTIFFs are written with terrio's own writer; COGs pass GDAL's COG validator.
- Only the drivers listed in [Formats](formats.md) exist, unless terrio is built with the
  optional GDAL backend (below).

DXF exports use the native CAD writer when the `cad` feature is enabled, including builds
with `gdal`. Use the Rust `gdal_backend` API explicitly to select GDAL's DXF writer.
See [CAD drawings](formats.md#cad-drawings-dwg-and-dxf) for the native subset.

## Intentional divergences from GDAL

Terrio aims for GDAL/PROJ parity by default, verified against GDAL 3.13.3 and PROJ 9.9.1 in
CI conformance suites. The table below is the central registry of cases where terrio
deliberately differs from GDAL, why, and how to select GDAL's behavior where an opt-in exists.

| Area | Terrio default | GDAL behavior | Opt-in / control | Rationale & reference |
|---|---|---|---|---|
| Warp chunk-grid invariance | `TERRIO_WARP_GRID=STABLE` (resampling results do not vary with output tiling/chunking) | Chunk-dependent edge sampling in `gdalwarp` | Set `TERRIO_WARP_GRID=GDAL` or pass `--grid-invariant false` | Deterministic outputs across memory limits and streaming chunks ([CLI docs](cli.md)) |
| `warp` area resamplers at the source's edges, and `mode` of floating-point values | Weighs each source pixel by its exact overlap with the output pixel's footprint (the quadrilateral of its corners for `sum`; the box between two opposite corners for the others, as in GDAL); leaves alone an output pixel that only touches the source, or reaches a source pixel by no more than the rounding of the grid's coordinates (1e-10 of a pixel, or more for fine pixels at large coordinates); `mode` takes the value that covers the most | `gdalwarp` weighs the source's edge pixels by the part of the output pixel beyond the edge, can repeat the edge row or column of a flipped source outside it, drops part of some `sum` footprints, allows 1e-10 of a pixel for rounding whatever the grid (and nothing for `sum`), so that pixels of about 0.1 m at UTM coordinates can be filled beside valid data, and its floating-point `mode` can return a value that covers less than another | N/A | Exact area weights ([#703](https://github.com/opengeos/terrio/issues/703)); the `warp-matrix` [conformance suite](testing.md) checks them |
| GDAL release arithmetic profile | `TERRIO_GDAL_COMPAT=3.13` (GDAL 3.13.x resampling, NaN handling, and packed `NBITS` rules) | GDAL 3.12.x, which rasterio 1.5's wheels bundle, differs in cubic/lanczos/average/RMS kernels and `NBITS` handling | Set `TERRIO_GDAL_COMPAT=3.12` (or `--kernel-version 3.12` on `warp`) | Follows the current GDAL release while keeping GDAL 3.12 parity available ([CLI docs](cli.md)) |
| `warp --crop-to-cutline --tr` with `CUTLINE_ALL_TOUCHED=YES` | Starts the output from the source's pixel edges, unless it is reprojected or rotated | `gdalwarp` starts it from multiples of the resolution, as with `-tap` | Add `--tap` for GDAL's grid (for a cutline in another CRS, see also below) | GDAL's grid can miss pixels the cutline touches when the source's edges are not on those multiples ([CLI docs](cli.md#warp)) |
| `warp --crop-to-cutline` with `CUTLINE_ALL_TOUCHED=YES` on a south-up or east-west mirrored source | Rounds the extent outwards to the source's pixel edges, as for a north-up source. With neither `--tr` nor `--ts`, a north-up source mirrored east to west still gets a single column, as in GDAL | Without `-tr`, `gdalwarp` rounds the extent inwards along the flipped axis | N/A | GDAL's extent drops pixels the cutline touches |
| `warp --crop-to-cutline` with a cutline in another CRS | Follows the curve of the cutline's edges in the source's CRS | `gdalwarp` transforms only the cutline's vertices to the source's CRS | Add vertices along the edges for the same extent in GDAL | GDAL's extent can cut off part of a cutline with long edges and few vertices |
| GeoTIFF first-image mask flags (`1/5`) | Honors a reduced-resolution first image/mask pair marked `NewSubfileType` `1` and `5` (including external `.ovr` files) | GDAL 3.13.3 ignores a mask marked `5` on the first image | Normalize flags to `0/4` for identical reads in GDAL | Requested in [#748](https://github.com/opengeos/terrio/issues/748); see [Deliberate TIFF mask difference](gdal-parity-recommendations.md#deliberate-tiff-mask-difference) |
| Metadata items of `warp` and `raster-clip` | Leaves out dataset `STATISTICS_*` items, a GeoTIFF's `TIFFTAG_*` items, those that PCRaster, GRIB and netCDF files are written by (a bounding-box clip keeps the GRIB ones), the `.prj` text of text grids and the `BAND_<n>#*` items of netCDF and GRIB bands, and keeps the band's unit in a bounding-box clip | `gdalwarp` and `gdal raster clip` copy dataset `STATISTICS_*` items; a bounding box smaller than the raster loses the unit | N/A | The statistics describe the source's pixels, not the output's; see [the CLI guide](cli.md) |
| Antimeridian `transform_bounds` | Expands wrapping geographic longitude bounds to full `[-180, 180]` (in target angular units) | Can produce wrapped or split intervals depending on densification | Densify manually if an inverted `min_x > max_x` box is wanted | Guarantees valid `min_x <= max_x` bounding boxes for spatial queries and clipping |
| `translate` whole-image `average`/`rms`/`mode` | Reads the translated window whole before aggregating | `gdal_translate` reads swaths/blocks independently, which can shift edge pixels | N/A (matches rasterio) | Avoids block-boundary artifacts in downsampled outputs |
| `mosaic` of tiles that are resampled and reach past the output's last column or row by part of a pixel | Uses the whole tile, which ends past the output's edge | `gdalbuildvrt` cuts the tile at the output's edge (the output's size is a rounded number of pixels) and rounds the cut to whole source pixels when it is read, which scales the tile slightly | N/A | Every pixel is taken from its own place in the tile. With nearest neighbour, about one pixel in a thousand was that of a neighbour in GDAL's output, for a tile with pixels 0.7 times as large as the other's (GDAL 3.13.4) |
| Invalid or lossy PROJJSON export/import | Refuses CRSs it would misdescribe (auxiliary spheres `+R_A`/`+R_C`, non-finite parameters, dynamic CRSs without epoch, unsupported parameters) | PROJ may drop unknown parameters or approximate lossy forms | Use WKT or an authority code when round-tripping full definitions | Prevents silent coordinate corruption during serialization |
| Legacy GeoKey fallbacks | Reads `ProjScaleAtCenterGeoKey` on Stereographic when `ProjScaleAtNatOriginGeoKey` is absent, and `ProjStdParallel1GeoKey` on Polar Stereographic without an origin latitude | libgeotiff uses `k=1` for Stereographic and `lat_ts=0` at north pole for Polar Stereographic | Write standard `ProjScaleAtNatOriginGeoKey` and `ProjNatOriginLatGeoKey` | Preserves compatibility with files written by earlier terrio releases and third-party writers |
| Vector tile (MBTiles / PMTiles) omitted FIDs | Assigns deterministic sequential feature IDs when MVT features omit `id` | OGR assigns 0-based or driver-specific synthetic FIDs | Include explicit feature IDs in source tiles | Deterministic feature iteration across streaming reads |
| Native CAD (DWG/DXF) driver priority | Native `cad` driver takes priority over the optional GDAL backend for DXF/DWG | GDAL uses its own DXF driver | Use `GDAL:` prefix for reads, or `gdal_backend::write_vector` explicitly for DXF writes | Keeps pure-Rust behavior consistent whether `--features gdal` is enabled or not |
| Resource limit refusals with `--features gdal` | `ResourceLimit` / `DecodedLimitExceeded` errors are terminal and never fall back to GDAL | GDAL has no equivalent unified native memory/expansion budget | Raise the relevant budget option (for example `TERRIO_GDAL_MAX_VECTOR_BYTES`) | Prevents untrusted inputs from bypassing native safety limits via fallback |
| Remote grid fetch-failure tracking | Records network fetch failures per grid name until `reset_grid_cache()` or `register_grid()`, so subsequent points falling back out of that grid also error, and batch 3D callers (such as vector reprojection) propagate `transform_3d` errors for the call | PROJ 9.9.0 tracks network errors per call and reports per-point `HUGE_VAL` in batch transforms | Call `reset_grid_cache()` or register the grid locally via `register_grid()` | Matches horizontal datum `transform_with` failure tracking and avoids silent fallback to ballpark after a network failure |

## The optional GDAL backend

For the long tail of formats (NITF, KEA, PCIDSK, SQLite, ODS and XLS spreadsheets...),
terrio can hand files to GDAL. The backend is a cargo feature, `gdal`, off by default: it adds
a C dependency, and builds need GDAL 3.4 or later installed where `pkg-config` (or
`GDAL_HOME`) finds it.

```sh
cargo install terrio-cli --features gdal
```

```toml
[dependencies]
terrio = { git = "https://github.com/opengeos/terrio", features = ["gdal"] }
```

DWG/DXF also have [native CAD drivers](formats.md#cad-drawings-dwg-and-dxf). They take
priority by default; use the explicit GDAL backend to select GDAL's DXF behavior.

With the feature enabled:

- `terrio::open`, `open_raster`, `open_vector` and `list_layers` (and every command) fall back to
  GDAL when terrio's own drivers cannot open a path. terrio's drivers keep priority for the
  formats they know; when GDAL cannot open a file either, terrio's error is reported.
  Errors classified as resource refusals (`ResourceLimit`, `DecodedLimitExceeded`, or I/O
  `OutOfMemory`) are terminal and never retried through GDAL. This includes Terrio's native
  parser, expansion, chunk and allocation budgets. Generic parser/data errors remain eligible
  for fallback. GDAL's own resource refusals are reported as such.
- A `GDAL:` prefix forces GDAL, even for formats terrio reads itself: `terrio info GDAL:dem.tif`,
  or `--driver gdal` on `terrio info` and `terrio convert`.
- GDAL's dataset names work as they are: `NITF_IM:0:file.ntf`, and with a `GDAL:`
  prefix those terrio reads itself (`GDAL:HDF5:"file.h5"://group/dataset`,
  `GDAL:NETCDF:"file.nc":variable`). A container of subdatasets opens
  its first one and lists the others as `SUBDATASET_N_NAME` metadata, as `gdalinfo` does.
- Remote and zipped paths go to GDAL's virtual file systems (`/vsicurl/`, `/vsis3/`, `/vsizip/`).
- Rasters can be written with any GDAL driver: `terrio convert dem.tif dem.ntf -f NITF`
  (`--co KEY=VALUE` passes GDAL creation options). ERDAS Imagine (`.img`), which terrio reads
  itself, is written through GDAL.
- Vector layers can be written with any GDAL vector driver, as `ogr2ogr -f` writes them: ESRI
  File Geodatabases (`terrio convert roads.gpkg roads.gdb`, GDAL's `OpenFileGDB`), DXF, MapInfo,
  SQLite and SpatiaLite, GML, ODS and XLS spreadsheets... (`-f "MapInfo File"`, `--dsco KEY=VALUE` and
  `--lco KEY=VALUE` for GDAL's dataset and layer creation options). Fields, geometry types (Z
  included; a layer of unknown type gets the type its features share, single geometries promoted
  to multi ones as `-nlt PROMOTE_TO_MULTI` does) and CRSs are kept; an existing output is
  replaced.
- An output extension terrio has no driver for goes to the GDAL driver that claims it (`.gdb`,
  `.ntf`...), in `terrio convert` and in `terrio::write_vector` and
  `write_raster_dataset`.
- Bytes in memory: `terrio::memory::open_bytes` (and `open_raster_bytes`, `open_vector_bytes`)
  hands what terrio cannot read to GDAL through its `/vsimem/` file system, zip archives through
  `/vsizip/`; `memory::write_raster_bytes` and `write_vector_bytes` write the formats only GDAL
  has to bytes (several files, such as a File Geodatabase, as a zip archive; GDAL's `.aux.xml`
  sidecar left out). `gdal_backend::open_bytes`, `write_raster_bytes` and `write_vector_bytes`
  take GDAL driver names directly.
- Complex bands (`CInt16`, `CInt32`, `CFloat32`, `CFloat64`) are read and written as complex
  datasets, and GDAL's `GEOLOCATION` metadata (swaths) is kept as the dataset's geolocation
  arrays.

What GDAL opens is converted into terrio's data model, so every operation works on it: rasters
are read into memory with all their bands, the geotransform, the CRS (identified as an EPSG code
the way `gdalsrsinfo -e` does), the first band's nodata value, scale and offset, and the dataset
metadata; vector layers keep their schema (list fields become JSON text), geometries (curves are
linearized) and CRS. Datasets opened this way report the `GDAL` driver.

```rust
# #[cfg(feature = "gdal")] {
let roads = terrio::open_vector("roads.gpkg", &Default::default())?;
// An ESRI File Geodatabase, with a layer creation option.
let lco = [("FEATURE_DATASET".to_string(), "transport".to_string())];
terrio::gdal_backend::write_vector(&roads.layers, "roads.gdb", "OpenFileGDB", &[], &lco)?;
// A DXF drawing, as bytes.
let dxf = terrio::gdal_backend::write_vector_bytes(&roads.layers, "roads.dxf", "DXF", &[], &[])?;
// A NITF file from bytes: GDAL reads it from memory.
let ntf = terrio::memory::open_raster_bytes(std::fs::read("image.ntf")?, "image.ntf")?;
# }
# Ok::<(), Box<dyn std::error::Error>>(())
```

Not covered: rotated geotransforms and GCP-only georeferencing on the GDAL bridge,
appending to existing datasets through GDAL (`--append`), and updating GDAL datasets in place.

## Vector read budget

All GDAL vector reads, including explicit `GDAL:` paths and reads from bytes, share an
estimated retained-data budget across selected layers. The default is 1 GiB; set
`TERRIO_GDAL_MAX_VECTOR_BYTES` to a positive integer byte count to change it. Invalid
settings on explicit GDAL reads are argument errors. Exceeding the budget raises Rust `Error::ResourceLimit`
(Python `ResourceLimitError`, a `MemoryError`).

This introduces a default limit on GDAL vector reads that were previously unbounded.
A large read that previously succeeded can now be refused; raise the positive byte
budget for a trusted dataset that needs more retained data. Native driver reads
are unaffected by this GDAL-only setting.

The budget counts feature structs, every attribute cell (including missing/null values),
schema structs, layer/field names and retained CRS WKT, text/blob payloads and eight times the larger of
the original and linearized geometry WKB sizes as an estimate of nested Rust storage. The factor is deliberately conservative: a Rust coordinate retains optional Z/M storage even
for XY data, with additional vector capacity and nested containers. GDAL counts are queried only
when the layer advertises fast feature counting, allowing oversized sparse layers to be refused
before the first feature is read; other layers are checked
incrementally before each dense attribute allocation. Layer selection and spatial filters
apply before counting. This is an estimate of retained data, not a process-memory limit:
allocator capacity/overhead, GDAL's parser and caches, individual field conversions and
curve linearization workspace are outside it. Raster reads have no equivalent budget.

## Python wheels with GDAL

The Python wheels on PyPI are pure Rust, without the backend. The `gdal` feature of the Python
package builds it in from source (see [Installation](installation.md#with-the-gdal-backend)).
No prebuilt wheels bundle GDAL: they would ship GDAL's whole native stack (PROJ, GEOS, curl,
SQLite, HDF5 and the rest) under terrio's name, which works against terrio's purpose of reading
and writing geospatial data without C dependencies. Where GDAL is needed, build the `gdal`
feature against the GDAL you already have.
