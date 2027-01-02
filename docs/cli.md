# Command Line

## Commands

Every command, in alphabetical order. `terrio --help` prints this list, and
`terrio <COMMAND> --help` prints a command's full options.

| Command | Description |
|---|---|
| [`as-features`](#as-features) | Write one vector feature per pixel |
| [`attach-palette`](#palette-conversion) | Attach a palette without changing index values |
| [`blend`](#blend) | Blend two Byte images with alpha and opacity |
| [`buffer`](#vector-topology) | Planar buffer in input CRS units, with round caps and joins |
| [`calc`](#calc) | Raster algebra: band math in NumPy syntax |
| [`catalog`](#catalog) | Read an indexed raster catalog |
| [`centroid`](#geometry-operations) | Compute one centroid per feature |
| [`check`](#check) | Read all exposed content to detect decoding failures |
| [`check-coverage`](#check-polygon-coverages) | Find errors in polygon coverages |
| [`clean`](#vector-topology) | Clean up vector geometries |
| [`clean-collar`](#clean-collar-and-nearblack) | Clean the noisy collar of an image |
| [`clean-coverage`](#clean-polygon-coverages) | Repair polygon coverages |
| [`combine`](#vector-geometry-commands) | Combine geometries into collections |
| [`compare`](#compare) | Compare two rasters |
| [`concat`](#concat) | Concatenate vector layers and datasets |
| [`concave-hull`](#vector-geometry-commands) | Compute the concave hull of each feature |
| [`contour`](#contour) | Trace contour lines or polygons from a raster band |
| [`convert`](#convert) | Convert a dataset to another format |
| [`convex-hull`](#vector-geometry-commands) | Compute the convex hull of each feature |
| [`create`](#create) | Create a vector dataset or layer |
| [`create-raster`](#raster-management) | Create a raster filled with burn values |
| [`crs`](#crs) | Describe a CRS, or transform coordinates between two |
| [`dataset-copy`](#dataset-copy-dataset-rename-dataset-delete-dataset-files) | Copy a dataset and every associated file |
| [`dataset-delete`](#dataset-copy-dataset-rename-dataset-delete-dataset-files) | Delete a dataset's owned files |
| [`dataset-files`](#dataset-copy-dataset-rename-dataset-delete-dataset-files) | List the owned files of a dataset |
| [`dataset-rename`](#dataset-copy-dataset-rename-dataset-delete-dataset-files) | Rename a dataset and its associated files |
| [`dem`](#dem) | Terrain analysis: hillshade, slope, aspect and more |
| [`dissolve`](#vector-topology) | Dissolve polygons across a layer or by selected attributes |
| [`edit`](#edit) | Edit the CRS, geometry type and metadata of vector layers |
| [`edit-raster`](#raster-management) | Edit a GeoTIFF in place |
| [`enhance`](#enhance) | Enhance contrast by lookup tables |
| [`export-schema`](#export-schema) | Print the OGR_SCHEMA JSON of a vector dataset |
| [`fill-nodata`](#fill-nodata) | Fill raster holes by interpolation, as gdal_fillnodata |
| [`filter`](point-clouds.md#filters) | Filter a point cloud as PDAL's filters do |
| [`footprint`](#footprint) | Compute the exact valid-data footprint of a raster |
| [`formats`](#formats) | List the formats terrio reads and writes |
| [`gpkg-repack`](#geopackage-repacking) | Repack a GeoPackage in place |
| [`gpkg-tables`](#geopackage-stored-tables) | List a GeoPackage or SQLite database's stored tables or rows |
| [`gpkg-validate`](#geopackage-validation) | Validate a self-contained GeoPackage |
| [`grid`](#grid) | Grid a point cloud into a raster |
| [`gti-create`](#rastervector-indexes-and-gti-creation) | Create a virtual-raster footprint catalog (GTI) |
| [`hsexport`](hyperspectral.md#command-line) | Export a hyperspectral cube to GeoTIFF, NetCDF or Zarr |
| [`hsextract`](hyperspectral.md#command-line) | Extract a hyperspectral signature at a point or pixel |
| [`hsinfo`](hyperspectral.md#command-line) | Inspect a hyperspectral scene and its wavelengths |
| [`identify`](#identify) | Identify many datasets from their headers |
| [`info`](#info) | Summarize a raster, vector dataset or point cloud |
| [`interlis-import`](#interlis-import) | Import an INTERLIS 2.3 file as a GeoPackage |
| [`interpolate-na`](#interpolate-na) | Fill missing pixels from all the valid ones |
| [`is-valid`](#vector-topology) | Report the validity of each feature's geometry |
| [`layer-algebra`](#vector-topology) | Polygon, line and point layer algebra (seven operations) |
| [`lineref`](#lineref) | Linear referencing (like ogrlineref) |
| [`list-crs`](#list-crs) | List the registry CRSs terrio resolves |
| [`make-point`](#make-point) | Make point geometries from coordinate fields |
| [`make-valid`](#vector-topology) | Repair invalid geometries |
| [`mcp`](#mcp) | Serve these commands to AI agents over MCP |
| [`mdappend`](multidim.md#incremental-native-netcdf-4-writes) | Append shared records to an unlimited NetCDF-4 dimension |
| [`mdconvert`](#native-multidimensional-arrays) | Convert native numeric data between netCDF-4 and Zarr |
| [`mdcreate`](multidim.md#incremental-native-netcdf-4-writes) | Declare a numeric NetCDF-4 schema without payloads |
| [`mdinfo`](#native-multidimensional-arrays) | Inspect native scientific groups, dimensions and arrays |
| [`mdmosaic`](#multidimensional-mosaics) | Mosaic multidimensional arrays by dimension coordinates |
| [`mdread`](#native-multidimensional-arrays) | Read a native multidimensional hyperslab |
| [`mdwrite`](multidim.md#incremental-native-netcdf-4-writes) | Replace an arbitrary numeric NetCDF-4 window |
| [`mosaic`](#mosaic) | Mosaic rasters into one, or into a virtual raster |
| [`nearblack`](#clean-collar-and-nearblack) | Set nearly black or white borders to exact values |
| [`neighbors`](#neighbors) | Focal statistics and convolution kernels |
| [`nodata-to-alpha`](#nodata-to-alpha) | Replace nodata values with an alpha band |
| [`overlay`](#vector-topology) | Overlay valid polygon layers |
| [`overviews`](#raster-management) | Build, delete or refresh GeoTIFF overviews |
| [`palette-to-rgb`](#palette-conversion) | Expand a palette-index image to RGB or RGBA |
| [`pansharpen`](#pansharpen) | Weighted Brovey pansharpening |
| [`parquet-create-metadata`](#parquet-metadata-files) | Create a metadata-only Parquet file |
| [`partition`](#partition) | Split a vector dataset into files by field values |
| [`pipeline`](#pipelines) | Chain raster and vector operations |
| [`pixel-info`](#pixel-info) | Query pixel values at given positions |
| [`polygonize`](#polygonize) | Turn a raster band into polygons |
| [`preview`](#preview) | Draw a raster or vector dataset as a PNG or in the terminal |
| [`proximity`](#proximity) | Compute the distance to the nearest target pixel |
| [`raster-clip`](#raster-clipping) | Clip a raster to a bbox, geometry or template |
| [`raster-index`](#rastervector-indexes-and-gti-creation) | Create a raster footprint index, with optional GTI metadata |
| [`rasterize`](#rasterize) | Burn vector geometries into a raster |
| [`reclassify`](#reclassify) | Map values or ranges of values to new values |
| [`rename-layer`](#rename-layer) | Rename vector layers |
| [`retile`](#retile) | Retile mosaics into overlapping files and pyramids |
| [`rgb-to-palette`](#palette-conversion) | Convert RGB Byte images to indexed color |
| [`rpftoc-create`](#rpf-table-of-contents) | Create an A.TOC index from existing CADRG frames |
| [`sample`](#sample) | Sample raster bands at points |
| [`segmentize`](#vector-geometry-commands) | Add vertices to limit segment length |
| [`set-field-type`](#set-field-type) | Change the type of vector fields |
| [`set-geom-type`](#vector-geometry-commands) | Change geometry types and dimensions |
| [`sieve`](#sieve) | Merge small raster areas into their largest neighbour |
| [`simplify`](#vector-geometry-commands) | Simplify features with Douglas-Peucker |
| [`simplify-coverage`](#simplify-polygon-coverages) | Simplify shared polygon coverage boundaries |
| [`singlepart`](#geometry-operations) | Split multipart geometries and collections |
| [`sort`](#vector-geometry-commands) | Sort features spatially |
| [`spatial-join`](#spatial-join) | Join the fields of another layer by location |
| [`sql`](#sql) | Query vector layers with read-only SQL |
| [`stac`](#stac) | Create STAC metadata |
| [`swap-xy`](#vector-geometry-commands) | Swap the X and Y coordinates of every geometry |
| [`tile`](#separate-file-raster-tiles) | Generate separate XYZ/TMS raster tiles in a directory |
| [`translate`](#translate) | Subset, resize, rescale or change the type of a raster |
| [`ui`](#ui) | Run these commands from forms in your browser |
| [`unscale`](#unscale) | Apply band scales and offsets |
| [`update`](#update) | Update a vector dataset from another |
| [`update-raster`](#raster-management) | Write a raster into an existing GeoTIFF |
| [`validate-cog`](#validate-cog) | Check that a GeoTIFF is a Cloud Optimized GeoTIFF |
| [`vector-clip`](#vector-clipping) | Clip features to a bbox, geometry or template |
| [`vector-grid`](#vector-grid) | Grid scattered vector points into a raster |
| [`vector-index`](#rastervector-indexes-and-gti-creation) | Create a vector envelope index of vector dataset layers |
| [`vertices`](#geometry-operations) | Extract vertices as points |
| [`view`](#view) | Pan and zoom a raster or vector dataset in your browser |
| [`viewshed`](#viewshed) | Single or cumulative viewsheds and minimum visible height |
| [`vpc`](#vpc) | Build virtual point clouds (.vpc) from point cloud tiles |
| [`vsi`](#vsi) | Manage local, in-memory, cloud and archive files |
| [`warp`](#warp) | Reproject and resample rasters (like gdalwarp) |
| [`xyz`](#xyz) | Write raster pixels as XYZ text (like gdal2xyz.py) |
| [`zonal-stats`](#zonal-stats) | Compute per-polygon statistics of raster bands |

`filter`, `lineref`, `stac`, `vpc` and `vsi` have subcommands: run `terrio filter --help` to list them.

The rest of this page groups the commands by what they work on: inspecting data, moving
datasets, rasters, vectors, multidimensional arrays and point clouds, then automation.

Install it with `curl -LsSf https://terrio.dev/install.sh | sh` (on Windows,
`irm https://terrio.dev/install.ps1 | iex` in PowerShell), `pip install terrio` or
`cargo install terrio-cli`; see [Installation](installation.md).

Every input can be a local path, a URL, a cloud object or a zip archive member; see
[Remote Data](remote-data.md). Outputs are local, except those of `terrio vsi`, [GeoTIFFs and COGs](remote-data.md#writing-geotiffs-and-cogs), [GeoParquet files](remote-data.md#writing-geoparquet-files) and [Zarr stores](remote-data.md#writing-zarr-stores). Run `terrio <COMMAND> --help` for the full
option list.

The commands that take any number of inputs (`mosaic`, `warp`, `concat` and `filter merge`) read
them from a file too, as GDAL's `--input @filelist.txt` does. `pansharpen` does not: its inputs
have fixed roles, the panchromatic band first, and spectral inputs may carry `,band=N`. `@FILE`
stands for the paths listed in FILE, one per line, with relative paths taken from the working
directory. Unlike GDAL 3.13, which opens each line as written and fails on a blank line, terrio
skips blank lines, trims whitespace around paths and ignores a byte-order mark at the start of the
file. A list must be a regular file of at most 64 MiB. As in GDAL, every input beginning with `@`
is read as a list: name a file whose name begins with `@` as `./@name.tif`. The [MCP tools](#mcp)
refuse `@FILE`, since errors naming listed paths would let a client read a text file back line by
line; MCP clients pass the inputs as arguments instead. They also refuse the GML `--oo XSD=`
option, which reads a further file or URL, and the `--check-links` and `--download-schemas` of
[`stac validate`](#stac-validate), whose errors do not quote the document there. Lists mix with paths given directly:

```sh
terrio mosaic @filelist.txt naip.vrt
terrio warp @filelist.txt extra.tif out.tif --t-srs EPSG:3857
```

These commands also expand wildcards in an input's file name themselves, as GDAL's `gdal raster
mosaic` does, for [`terrio ui`](#ui), MCP clients and Windows shells, which pass them on unexpanded:
`*` stands for any run of characters and `?` for one. The input is replaced by the files of its
folder that match, sorted by name. Folders do not match (name a folder dataset such as a Zarr store
directly); names beginning with `.` match only a pattern that does too, and case is ignored on
Windows. Wildcards in folder names are not expanded, nor are URLs, `/vsi` paths or
an input that exists as written, and a pattern that matches nothing is an error. Quote the pattern
in a POSIX shell to have terrio expand it, or leave it unquoted to have the shell do so:

```sh
terrio mosaic 'tiles/*.tif' mosaic.tif
terrio mosaic 'scenes/LC08_*_B4.TIF' extra.tif b4.vrt
```

## identify

```sh
terrio identify scene.tif countries.fgb --json
terrio identify ./data --recursive --report-failures --json
terrio identify raw.dat --deep
```

Identifies formats using at most the first 16 KiB of each file, without decoding
pixels or features. Local files, individual HTTP/cloud objects and local Zarr or
Arc/Info grid directories are supported. HTTP sends one prefix GET plus any redirect
or retry GETs, and stops reading after 16 KiB even when the server ignores Range; transport buffering can
receive additional bytes. Identification is not an integrity check: a damaged file
can retain a recognizable signature. Only formats enabled in the build are reported.

Inputs retain their order; directory children are sorted. `--recursive` descends
into local directories and stops at recognized dataset directories. `--force-recursive`
also scans inside recognized directories. Nested directory symlinks are skipped.
Remote directory traversal is not supported. `--report-failures` includes unknown
formats and I/O errors; otherwise they are omitted. These reported failures do not
change the command's success exit status, matching GDAL dataset identification.

`--deep` permits existing raster/vector readers as a fallback for formats requiring
companion files, such as an ENVI data file. The report marks those results with
`deep: true`. A fallback reader can materialize formats without lazy metadata support.
Archives require this fallback, except `.kmz` files: the ZIP header alone does not
identify KMZ; that case also requires the filename hint. Signatures beyond
the prefix can be missed. SQLite containers use `.gpkg`/`.mbtiles` filename hints as GDAL does, including
SQLite files whose application ID is unset; this does not validate their tables.
Text formats may need filename hints; raw SRTM HGT tiles
require their tile filename and total size. Generic format names (`JP2`, `KML`,
`HDF5`) can differ from GDAL's installed driver implementation names.

JSON is an array of records with `name`, `driver`, `kinds`, `multidimensional` and
`deep`; failures have `name` and `error` instead of driver metadata. `kinds` describes
the formats supported by a container, rather than verifying which tables it holds.
URL credential parameters are redacted from display names. MCP exposes `identify`
as a read-only tool with the same options. Recursive scans enumerate the requested
local tree without an entry or depth cap; scope the input directory accordingly.

Python exposes `terrio.identify(path_or_paths, recursive=False, force_recursive=False,
deep=False, report_failures=False)`. Uploaded immutable bytes accept `filename=...`
instead of native scan options. Python always returns a list of named records,
including for a single upload. JavaScript exposes `identify(uint8Array, filename?)`
or `identify({bytes, filename})`, returning format metadata or `null`. Only the first
16 KiB of JavaScript input is copied into WASM. Uploaded bytes do not use the deeper
native reader fallback.

## check

```sh
terrio check scene.tif --json
terrio check scene.tif --overviews --masks --json
terrio check countries.gpkg
terrio check scientific.nc
```

Reads every exposed base-resolution raster band, vector layer or numeric
scientific array. Successful checks exit with status 0 and report content counts;
reader errors exit with status 1. JSON reports contain `raster_samples`,
`raster_windows`, `mask_samples`, `layers`, `features`, `arrays`, `array_elements`
and `points`. Errors use the usual CLI diagnostic instead of a success report.
MCP exposes `check` as a read-only tool.

The default matches `gdal dataset check`'s base-band scope. `--overviews` also reads
the exposed raster pyramid; `--masks` reads per-dataset masks at every checked
level. These options do not request generated alpha/nodata masks. GeoPackage roots
include every exposed feature layer and raster table; explicit subdataset names
check the selected raster. Scientific roots include coordinates, scalar arrays
and nested groups; unsupported array types fail explicitly. Point-cloud builds
also read all exposed point records.

Lazy raster readers use two-dimensional value windows of about 8 MiB, aligned to
source blocks when they fit. The window planner uses the base level block shape
for overviews too; an overview with a different block shape can decode a tile
more than once. Very wide images do not require a whole tile row in
memory. Requested masks add up to one byte per window pixel on top of the value
window budget, plus any codec working buffers. A compressed block larger than this budget can be decoded once per window
that intersects it: a 16-row strip that only fits eight rows per window can require
two decodes. Scientific arrays use their storage chunk shape when its decoded values
fit the same budget; unknown or oversized chunks use bounded hyperslabs and may
also be decoded repeatedly. Stream-capable vector readers use batches. Input storage, codec working buffers and readers without lazy support
retain their existing memory behavior. Checking all content can require reading
the entire source, including remote data. Identification alone remains a separate
bounded-header operation.

A successful check establishes that the reader reported no errors, not that the
file matches its original bytes. Valid-valued mutations and corruption tolerated
by a driver can pass. GDAL 3.13.3 and Terrio both accept the malformed GeoPackage
geometry-blob fixture in the conformance suite; the damaged compressed TIFF and
truncated GeoJSON fixtures fail in both.

Python exposes `terrio.check_dataset(path_or_bytes, filename=None,
overviews=False, masks=False)`, returning counts or raising a reader exception.
`filename` is an upload hint only. JavaScript exposes
`checkDataset(uint8Array, filename, {overviews, masks})`; it owns the full upload
for decoding. Native scientific handles also expose `MultidimDataset.check()`
in Python and JavaScript, including JavaScript Zarr stores opened in memory.

## info

```sh
terrio info INPUT [--json] [--stats] [--hist] [-l LAYER]... [--oo KEY=VALUE]...
```

Prints the driver, size, bands, data types, nodata, geotransform, CRS and extent of a raster, or
the layers, geometry types, feature counts, CRS, extent and fields of a vector dataset. `--stats`
computes band minimum, maximum, mean and standard deviation over valid pixels. Remote GeoTIFFs are
summarized from their header alone, and their overviews are listed. The subdatasets of netCDF,
HDF5 and GeoPackage files are listed as `gdalinfo` lists them (`SUBDATASET_N_NAME` and
`SUBDATASET_N_DESC`).

A shapefile, local or at a URL, is summarized from the headers of its files, as `ogrinfo -so`
summarizes it: the feature count is the number of records in the `.shx`, records marked deleted
in the `.dbf` included, and the extent the bounds in the `.shp` header; a type with Z or M values
reads its first 100 geometries for them (or is read whole when they would take more than
1 MiB). With `-l` or `--oo`, and for a shapefile without an
`.shx` or `.dbf`, the features are read: deleted records are left out of the count and the extent.

A rotated raster's extent is the box around its four corners, and its text summary prints the
geotransform in place of a pixel size. The WGS 84 extent is the box of the
four transformed corners, as in `gdalinfo`, so it can miss an edge that bulges beyond them under a
strongly curved projection.

`--oo KEY=VALUE` opens a vector dataset with an open option, as `convert --oo` does: for
example the HEC-RAS options that join stored results to a layer (`terrio info plan.p03.hdf -l
mesh_cells --oo "CELL_SUMMARIES=Maximum Water Surface"`; see [HEC-RAS](hecras.md)).

`--hist` computes each band's histogram as `gdalinfo -hist` does, and prints it as it does
(`256 buckets from -0.5 to 255.5:` and the counts; a `histogram` object of `count`, `min`, `max`
and `buckets` in the JSON): 256 buckets over -0.5 to 255.5 for Byte bands and -128.5 to 127.5 for
Int8 bands; for the other types over GDAL's approximate minimum and maximum (statistics stored
in the file's metadata or `.aux.xml` sidecar, the format's own range, the smallest overview of more
than 2500 pixels, or a sample of the blocks), widened by half a bucket on each side; with
`--stats`, over the exact minimum and maximum. Nodata and NaN pixels are not counted, values
outside the range fall in the first or last bucket, and a histogram GDAL stored in the `.aux.xml`
sidecar is used as it is. The results are identical to `gdalinfo -hist`'s for GeoTIFFs (strips,
tiles, overviews) and the formats GDAL reads by scanline.

## formats

```sh
terrio formats [--json]
```

## crs

```sh
terrio crs CRS [--wkt] [--json]
terrio crs CRS [--projjson | --proj4 | --proj4-gdal | --wkt1-strict]
terrio crs SRC --to DST [--s_coord_epoch YEAR] [--t_coord_epoch YEAR] X Y [X Y ...]
echo "X Y [Z [T]]" | terrio crs SRC --to DST [--s_coord_epoch YEAR] [--t_coord_epoch YEAR]
```

As `gdaltransform`: lines of standard input with a height transform it too, with a time (a decimal
year) use it for time-dependent transformations, and a point that cannot be transformed prints
`transformation failed.`. Without `--to`, prints the CRS's label, name, geographic/geocentric flags,
axis order, body, conversion parameters and, for a vertical or compound CRS, its vertical axis (name,
EPSG code when known, direction, unit and metres per unit). `--json` prints that description as a JSON
object (including `axes`, `vertical_axis` for vertical or compound CRSs, and `wkt` when `--wkt` is also
given). Datum shift grids and geoid models are used when they can be found (see
[Coordinate Systems](crs.md#datum-shift-grids)). `--projjson` prints only the CRS as PROJJSON, so that
`terrio crs CRS --projjson > crs.json` writes a PROJJSON file (see
[Writing PROJJSON](crs.md#writing-projjson)); it cannot be combined with `--to` or `--wkt`.
`--proj4` prints only the PROJ string, as `projinfo -o PROJ` writes it, which leaves out the
datum transformation of an EPSG CRS (see [Writing PROJ strings](crs.md#writing-proj-strings)).
`--proj4-gdal` prints the PROJ string GDAL 3.13.3 writes. For an EPSG or ESRI code, or a WKT whose
root names one, it adds GDAL's `+towgs84` where PROJ finds a single transformation to WGS 84 for the
CRS's area of use (EPSG:31467 gets one; EPSG:27700 has several, so it gets none), and a compound
CRS's geoid model.
`--wkt1-strict` prints only the WKT 1 without GDAL's PROJ4 extension, for a `.prj` file whose
readers ignore it, and fails where WKT 1 needs the extension or PROJ writes none (see
[Writing strict WKT 1](crs.md#writing-strict-wkt-1)).

## list-crs

```sh
terrio list-crs albers --authority EPSG --kind projected   # EPSG:3577 "GDA94 / Australian Albers"...
terrio list-crs 3577 --json
terrio list-crs --kind geographic_2d --include-deprecated
```

Lists the CRSs of the registries terrio carries, one per line as `projinfo --list-crs` prints
them (`EPSG:3577 "GDA94 / Australian Albers"`, then ` [deprecated]`), without network or PROJ.
Words filter by name or code (each must be in the name or begin the code or `AUTHORITY:CODE`),
`--authority` (`EPSG`, `ESRI`, `IAU_2015`) and `--kind` (`geographic_2d`, `geographic_3d`,
`geocentric`, `projected`, `vertical`, `compound`, `other`) are repeatable, and deprecated CRSs
are left out unless `--include-deprecated`. `--json` prints each CRS's name, kind, deprecation,
area of use and its bounds, projection method and celestial body, as GDAL's
`OSRGetCRSInfoListFromDatabase` gives them. For MCP calls, supply search words and/or
authority/kind filters: an unfiltered listing exceeds the server's 100,000-byte output cap
and is truncated. See [Listing registry CRSs](crs.md#listing-registry-crss).

## pixel-info

`-o -` writes text formats to standard output; binary/vector formats require a file path.

```sh
terrio pixel-info dem.tif 100 200                          # column, line; GeoJSON
terrio pixel-info --position-crs WGS84 -r bilinear dem.tif -105.5 39.5
echo "-105.5 39.5 site A" | terrio pixel-info -f text --position-crs EPSG:4326 dem.tif
terrio pixel-info --position-dataset sites.gpkg -f csv dem.tif
terrio pixel-info --position-dataset sites.gpkg dem.tif -o values.gpkg
```

Pixel values at positions, as `gdal raster pixel-info` and `gdallocationinfo` (`locationinfo`
is an alias). Positions are pairs of arguments (`X Y` or `X,Y`), `-p X,Y` (`--position`), lines of standard
input (an `X Y` pair, then any text, reported as extra content; GDAL's tokenizing, quotes
kept together) or the points of a vector dataset with `--position-dataset` (GDAL 3.13; centroids
of other geometries, `-l` for the layer, `--include-field NAME|ALL|NONE`). `--position-crs` is
`pixel` (column and line, the default), `dataset` (the raster's CRS) or any CRS, X being the
longitude or easting; with `--position-dataset` it defaults to the layer's CRS. `-b` selects
bands, `--overview N` (from 0) queries an overview with full-resolution positions, and
`-r nearest|bilinear|cubic|cubicspline` interpolates as GDAL's `GDALRasterInterpolateAtPoint`:
pixel centres at half-integers, kernels shifted inside at edges, no value when a bilinear kernel
touches nodata, nodata skipped by cubic kernels. Values are reported raw and with the band's
scale and offset applied.

`-f` selects the output: `geojson` (the default: `gdal raster pixel-info`'s feature collection,
points in the raster's CRS when it has an EPSG code, else in WGS 84;
`--promote-pixel-value-to-z` puts the value as Z), `csv` (GDAL 3.13's columns `geom_x`,
`geom_y`, the layer's fields or `extra_content`, `column`, `line`, `band_N_raw_value`,
`band_N_unscaled_value`, numbers as `%.15g`), `text` (`gdallocationinfo`'s report),
`value` (`gdallocationinfo -valonly`, with `--field-sep`) and `json` (a list of
`{input, extra, column, line, xy, bands: [{band, value, unscaled}]}`). With `text` and `value`,
the exit status is 1 when a position is off the raster, as `gdallocationinfo`'s. `-o` writes
the GeoJSON, CSV or a vector layer of points (any vector format) to a file. Vector-file output records
missing/off-raster samples as null and returns normal write success.

Only the 64 x 64 pixel blocks around the positions are read: two cubic queries of a 51 MB
USGS GeoTIFF served over HTTP fetched 1.8 MB in 3 requests.

Compared with GDAL 3.13.3 (`gdal raster pixel-info` and `gdallocationinfo`) in the
`raster-query` conformance suite: of 67 cases, 64 identical (GeoJSON and CSV values parsed;
text and `-valonly` byte for byte) and 3 within tolerance: positions in WGS 84 on a custom Albers
raster (column, line and geometry within 4e-14 relative, from Terrio's projection arithmetic)
and one scale/offset product one ULP from GDAL's build. Formatting differences: GeoJSON
whitespace (values are identical); CSV follows GDAL 3.13 (3.12's columns were `input_x`,
`input_y`, `extra_input` with 17 significant digits). Not supported: complex bands, VRT
`LocationInfo` (source files), GDAL pipelines, `-xml`, `-lifonly` and `-E`.

Pixel-info edge cases follow GDAL 3.13.3: a position layer without a CRS uses pixel
coordinates; interpolated integer bands truncate GeoJSON `raw_value` while retaining
fractional `unscaled_value`. Copied attributes can overwrite GeoJSON `column`, `line`,
`input_coordinate` and `extra_content`, and CSV can repeat those names. Rename those
input fields or select them out to retain computed properties. Vector-file output rejects
field names colliding with computed columns rather than writing an ambiguous schema.

The diagnostic `json` format uses JSON `null` for non-finite numbers; GDAL-compatible
GeoJSON can emit its non-standard `NaN`/`Infinity` tokens. Text prints non-finite locations
as `nan`/`inf`, not as pixel zero. A source-CRS transformation failure aborts the query,
matching GDAL 3.13.3; it is distinct from an ordinary off-raster position.

## compare

```sh
terrio compare reference.tif output.tif            # exit status: the number of differences
terrio compare reference.tif output.tif --skip-binary --json
terrio compare golden.tif new.tif --skip-all-optional
```

Compares two rasters as `gdal raster compare` (and `gdalcompare.py`) do, and prints GDAL's
report: one line per difference, worded and ordered as GDAL's, and exits with the number of
lines (capped at 255). The first raster is the reference. Identical files have no difference
and nothing else is compared; otherwise the report covers the file sizes and bytes, the
subdataset count, CRS, geotransform (relative tolerance 1e-10), band count and size, the
dataset's default, `RPC` and `GEOLOCATION` metadata, then per band its size, description, data
type, nodata value, color interpretation, pixels, overviews (each compared as a band), mask
flags and per-dataset mask (compared as a band), and band metadata; then each subdataset.
Metadata includes `.aux.xml` (PAM) items, GeoTIFF `TIFFTAG_*` items and RPC tags, as GDAL
reports them. Differing pixels add two lines per band: `1: pixels differing: N` and
`1: maximum pixel value difference: X`, computed in the union of both types (GDAL's
`GDALDataTypeUnion`); a NaN in one band only differs, NaNs in both do not.

`--skip-all-optional`, `--skip-binary`, `--skip-crs`, `--skip-geotransform`,
`--skip-overview`, `--skip-metadata`, `--skip-rpc`, `--skip-geolocation` and
`--skip-subdataset` skip what GDAL's options skip; sizes, band counts, descriptions, types,
nodata, color interpretations and pixels are always compared. `--json` prints
`{difference_count, differences: [{kind, band, subdataset, message}], bands: [{band,
data_type, pixels, pixels_differing, max_abs_diff}]}`, with every band, overview and mask
compared, including those without differences.

Rasters are read lazily: strips of rows by window (of every band at once), overviews from
their own levels, and the binary comparison compares sizes first and then reads a megabyte at a
time. Comparing two copies of a 51 MB USGS GeoTIFF served over HTTP with `--skip-binary
--skip-overview` fetched 76.5 MB in 10 requests; the binary comparison of two identical copies
read both files (103 MB). The MCP tool reports query statuses as results, not execution failures.
On the command line, status 1 can mean either one difference or an execution error;
status 2 can mean two differences or a command-line usage error. Check stderr and the
report for errors. `pixel-info` similarly uses status 1 for off-raster positions.
`--skip-all-optional` takes precedence over individual `--skip-*` flags.

Compared with GDAL 3.13.3 in the `raster-query` conformance suite: 20 of 21 cases give the
same lines and exit status. One known mask-count reporting difference is described below.

Differences: CRS mismatch lines print Terrio's WKT where GDAL
prints WKT2_2019; GDAL's metadata value line swaps the two values (`Reference ... has value
<input's>`), Terrio names them in reference, input order. Not supported: complex bands,
`--input-format`/`--open-option`, pipelines, and GDAL's per-dataset comparison of more than
10 pixel-interleaved bands (whose lines read `Band 1: ...`); `RPC` comes from GeoTIFF tags
only (not `_RPC.TXT`). Terrio opens a multi-variable netCDF/HDF5 container as its first
variable, so the comparison of two containers differs from GDAL's empty container datasets;
compare their subdatasets.

With GDAL 3.13.3, the internal-mask comparison reports 1,863,354 differing pixels
per band on the Landsat fixture, while direct GDAL mask reads and Terrio both count
2,568,634. Terrio retains the direct pixel count. The full 100-case rerun has 96
identical cases, three within the documented numeric tolerances, and this one
mask-report difference.

## stac

`terrio stac` creates the [STAC](https://stacspec.org) 1.1 Items of [rasters](#stac-raster) and
[point clouds](#stac-pointcloud), in [several formats](#stac-outputs), and [validates](#stac-validate)
items, collections and catalogs.

### STAC outputs

`stac raster` and `stac pointcloud` describe one dataset or many: several paths or URLs, wildcards, or
a text file of them (`@tiles.txt`). The output's name gives its format, or `--format` does:

| Output | `--format` | What is written |
| --- | --- | --- |
| `a.json`, `a.geojson` of one dataset | `item` | The item |
| `a.json`, `a.geojson` of several | `geojson` | An ItemCollection: all items in one GeoJSON file, for a GIS |
| `a.ndjson`, `a.jsonl`, `a.geojsonl` | `ndjson` | An item per line, for loading into a STAC API (pgstac) |
| `a.parquet`, `a.geoparquet` | `parquet` | [STAC GeoParquet](https://github.com/radiantearth/stac-geoparquet-spec) 1.1, for DuckDB, GeoPandas and large catalogs |
| `items/`, or an existing folder | `folder` | A `.json` file per item, named by its id |

```sh
terrio stac raster 'dems/*.tif' -o dems.parquet --datetime 2026-01-01 --with-proj
terrio stac pointcloud @tiles.txt -o tiles.ndjson --with-pointcloud
terrio stac raster dems/a.tif dems/b.tif -o items/
terrio stac raster 'dems/*.tif' -o dems.parquet --asset-base-url https://example.com/dems/
```

- Options such as `--datetime` apply to every item; `--id` and `--asset-href` are for one dataset.
- `--asset-base-url URL` links each asset to that folder and its file name, instead of the local file: for
  items made from local copies of files that are, or will be, published.
- A dataset that cannot be described does not keep the others from being written: it is listed at the end,
  and the exit status is 1. Nothing is written when all fail. A folder that is written again keeps the item
  that such a dataset had there.
- An output in a dataset that is a folder, such as a Zarr store, is refused, as it could replace the
  store's own files.
- A wildcard or list makes a collection even when it names one dataset. Without `-o`, the ItemCollection,
  or with `--format ndjson` its lines, are printed.
- A GeoParquet column has one type. Where the units of `proj:projjson` are names (`"degree"`) and objects,
  all are written as objects, which is the same CRS.
- STAC GeoParquet has a row per item, with its properties as columns, its times as timestamps, and its
  assets and links as nested columns. A field that only some of the items have is null for the others:
  `stac validate` takes it as absent, and other readers can give it as null.
  The STAC Collection is not included in the file.
- A GeoParquet field with values of several types is written as text, with a warning. Where the `nodata` of
  some rasters is `-9999` and of others `"nan"`, the numbers become `"-9999.0"`, which `stac validate` and
  some readers refuse: write such rasters to separate files, or use another format. Objects without any
  field are also written as text. Integers beside fractional numbers are written as floating-point
  numbers, or as text where one is past 2^53, which these cannot hold.
- Times in GeoParquet are UTC with microseconds: other offsets are converted, a date is its midnight, and
  further decimals are dropped. `proj:geometry` is WKB.
- A GeoParquet file with items across the antimeridian does not declare its bounding boxes as a `covering`,
  which would make readers that filter by area skip them. They compare the geometries instead.

#### Speed and memory

`--jobs N` (`-j N`) sets how many datasets are read at once. The items and their order are the same at
any setting. On a terminal, a count of the datasets done is shown.

| Read | Default jobs | Memory to allow per job |
| --- | --- | --- |
| Headers only (`--stats none`, or point clouds without `--with-pointcloud` or `--with-classification`) | 8 | 0.1 GB |
| Every pixel of tiled GeoTIFFs | 8, or the cores if fewer | 0.25 GB |
| Every point (`--with-pointcloud`, `--with-classification`) of LAS, LAZ, COPC or PLY files | one per core | 0.25 GB |
| Every point of E57 files | 1 | the size of the file |

These figures include reading every point or pixel for the statistics. LAZ files are read in pieces, on
one core each, so memory does not grow with their size: tiles of 81 to
210 MB (12 to 29 million points) each took 5 to 12 seconds and at most 0.1 GB, or 0.15 GB for a remote
COPC file. On a 24-core computer, 24 tiles of 81 MB took 30 seconds with `-j 4` and 7 seconds with
`-j 24`, which used 1.3 GB in all. The memory above leaves room for denser files.

- Lower `--jobs` to leave cores for other programs, or for files on a hard disk or a slow network drive,
  which are read faster a few at a time. `--threads N` limits the cores that they share, and the
  default jobs that follow the cores, but not the datasets read at once otherwise: each can use one more.
- A remote LAS or LAZ file that is not COPC is first downloaded to the temporary folder: allow disk space
  for one per job.
- Rasters in formats that are not read in pieces, such as PNG, take the memory of all their pixels.

### stac pointcloud

```sh
terrio stac pointcloud tile.copc.laz                                  # print it
terrio stac pointcloud tile.laz -o items/tile.json --with-pointcloud --with-proj   # beside the data
terrio stac pointcloud 'tiles/*.laz' -o tiles.parquet --with-pointcloud  # many, as STAC GeoParquet
terrio stac pointcloud https://example.com/tile.copc.laz --datetime 2024-06-01 \
  --collection lidar --collection-url ../collection.json
```

`stac pointcloud` creates the [STAC](https://stacspec.org) 1.1 Item of one point cloud (LAS, LAZ,
COPC, EPT, PLY or E57): its footprint in longitude and latitude, its date and its link, from the
header. A remote LAS or LAZ file that is not COPC is downloaded whole. Three options add extensions:

| Option | Adds |
|---|---|
| `--with-pointcloud` | `pc:count`, `pc:type` (`lidar`; `--property pc:type=eopc` replaces it), `pc:schemas`, the dimensions under PDAL's names, and `pc:statistics` |
| `--with-classification` | `classification:classes`, the number of points of each class (ground, building...) and their percentage; every point is read |
| `--with-proj` | the CRS, and the bounds in it with the heights (`proj:bbox`) |

Every point is read for `pc:statistics`, as `pdal info --stac` does: each dimension's count, minimum,
maximum, average, standard deviation and variance. `--stats none` leaves them out of the pointcloud
extension and reads only the header.

An item from the header alone is valid STAC, with the footprint, CRS, point count and dimensions: enough to
find and download tiles. Give `--datetime` for LAS and LAZ files that are not COPC, whose header has only
the file's creation date. The statistics let a tile be judged without downloading it: its range of
elevations (and stray points), when it was flown, its intensities. Those of codes, such as the average
`Classification`, have no meaning beyond their range: `--with-classification` counts each class.

- `--datetime` takes a date-time, a date, or `START/END`; without an offset it is UTC. By default it
  is the time of the first and last points, from the statistics (`--with-pointcloud`, `--with-classification`) or a COPC
  header, when they are stored as adjusted standard GPS time (converted to UTC), else the header's
  creation date, which is that of the file and not always of the survey.
- The geometry and `bbox` are those of the horizontal bounds. A compound CRS without a code is written
  as `proj:projjson`, vertical CRS included.
- The other options are those of [`stac raster`](#stac-raster).

### stac raster

```sh
terrio stac raster scene.tif --datetime 2024-06-01T10:30:00Z          # print it
terrio stac raster ortho.tif --datetime 2024-02-15 --start-datetime 2024-01-01 --end-datetime 2024-03-31
terrio stac raster scene.tif --with-proj --with-raster --with-eo       # with extensions
terrio stac raster dem.tif -o items/dem.json --stats exact             # beside the data: a DEM
terrio stac raster ortho.tif -o items/ortho.json --stats sample        # imagery
terrio stac raster s3://bucket/cog.tif --datetime 2024-06-01/2024-06-30 \
  --collection sentinel --collection-url ../collection.json --property platform=s2a
```

`stac raster` creates the [STAC](https://stacspec.org) 1.1 Item of a raster, as `rio stac` does: its
footprint in longitude and latitude, its date, and one asset with its `bands` (data type, nodata, unit
and statistics, which are part of STAC itself). Its extensions are off by default:

| Option | Adds |
|---|---|
| `--with-proj` | the CRS, shape, transform and bounds in the CRS, which `STACIT:` mosaics need |
| `--with-raster` | each band's scale, offset and sampling (area or point) |
| `--with-eo` | each band's common name, such as `red`, and the cloud cover |

An extension is declared only when the raster has some of its fields. Give `--with-raster` for a raster
with a scale or offset: the item's statistics are of the stored values.

| `--stats` | Reads | Use it for |
|---|---|---|
| `exact` (default) | every pixel | **DEMs** and other measurements, whose minimum and maximum matter |
| `sample` | the most detailed overview of at most 1024 x 1024 pixels, else the smallest one, else blocks spread over the raster | orthoimagery and other pictures, large remote files |
| `none` | the header | items without statistics |

A sample's mean and standard deviation are close to the exact ones, but it can miss the highest and
lowest pixels, and averaged overviews smooth them: use `exact` for DEMs. `rio stac` samples. The item
does not say which was used. A raster of at most 1024 x 1024 pixels is always read whole.
`terrio info`, `STAC:` and `STACIT:` names open the items ([formats](formats.md#stac)).

- `--datetime` takes a date-time, a date, or `START/END`; without an offset it is UTC. By default it
  is the raster's `ACQUISITIONDATETIME` (`IMAGERY` domain) or `TIFFTAG_DATETIME`, which many programs
  set to the time the file was written. A raster with neither is an error: `rio stac` gives the
  current time instead.
- `--start-datetime` and `--end-datetime` give an interval in place of `START/END`, and `--datetime` can
  then add one time that stands for it, such as the middle of a flight season; otherwise the item's
  `datetime` is null. A date is its midnight, UTC, so an interval that includes the last day ends at
  `2024-06-30T23:59:59Z`.
- `--output`/`-o` writes the item or [items](#stac-outputs), linking a local dataset relative to it;
  `--overwrite` replaces an existing file. `--asset-href` gives another link. Without it, the location is written as given, the
  query of a signed URL included, with a warning since it may hold an access token.
- `--id` (by default the file name without its extension), `--asset-name` (`data`), `--asset-role`
  (`data`), `--asset-media-type` (by default the format's; COGs are recognized), `--collection`,
  `--collection-url`, `--property NAME=VALUE` (a JSON value, else text) and `--extension URL`,
  which declares another extension, such as that of a property.
- `--a-srs CRS` gives the CRS of the coordinates, in place of the file's, for files with none or a wrong
  one: `--a-srs EPSG:3089+6360` also gives the vertical CRS. Nothing is reprojected and the files are not
  changed.
- `--densify-geom N` adds N points along each edge of the footprint, for edges curved in longitude and
  latitude (none in a geographic CRS, whose edges are straight); `--geom-precision` rounds its coordinates.

A footprint that crosses the antimeridian is a MultiPolygon cut there, and one around a pole reaches
it. A raster without a CRS or geotransform (one with only ground control points included) gets a null
geometry and a warning, where `rio stac` gives the whole world. `--a-srs` gives a missing CRS; a missing
geotransform must first be set in the file. Histograms are not written.

### stac validate

```sh
terrio stac validate item.json
terrio stac validate items/*.json --check-links
terrio stac validate "https://example.com/stac/search?collections=dem&limit=100" --json
```

The published binaries and Python wheels do not include this command: it needs a build with the
`stac-validate` feature, which is off by default for its size.

```sh
cargo install terrio-cli --features stac-validate
```

Other builds list the command, and it fails with "built without the `stac-validate` feature".

`stac validate` checks [STAC](https://stacspec.org) items, collections and catalogs, and lists of them
(a FeatureCollection of items, such as search results, or the collections of an API), against the JSON
Schemas of their STAC version and of each extension in their `stac_extensions`. Each error says where it
is, as `features[3].properties.datetime`. The exit status is 1 when a document is not valid or cannot
be read.

- The schemas of STAC 1.0.0 and 1.1.0 and of the extensions that `stac raster` and `stac pointcloud`
  write (projection, raster, EO, pointcloud and classification 2.0.0) are part of terrio, so their items
  are validated offline. Nothing is requested for others: a document that declares one is reported as not
  valid, with an error that names the schema that was not checked, given for each member of a list that
  declares it.
- `--download-schemas` downloads those schemas, and the ones they refer to, from the URLs that the document
  and its schemas name, so a document can then have terrio send requests to the servers it names. One
  that cannot be downloaded is an error. Headers set for every request (`GDAL_HTTP_HEADERS`) are sent
  only to the origin (scheme, host and port) of a remote document that you name, not to other origins of
  schemas; those set for a URL prefix are sent there. Schemas are never read from local files.
  `--check-links` does not turn this on, nor does this turn on `--check-links`.
- Inputs can have wildcards or be listed in a file, `@items.txt`, as for [`warp`](#warp).
- Newline-delimited JSON and STAC GeoParquet are validated as lists of their items. Fields that are null in
  a GeoParquet file are taken as absent.
- `--check-links` also checks that each asset and link exists, local or remote; of a remote
  file, one byte is read.
  Links that are templates or need a request other than `GET`, such as a `POST` search, are passed over;
  those that name no file, such as `mailto:`, give a warning.
  A remote document's assets that would be read with your credentials are left unchecked, with a warning,
  unless `TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS=YES`.
- `--json` prints an array with, for each input, `input`, `valid`, `type`, `count`, `errors`, `warnings`,
  `schemas` and `links_checked`, or for one that cannot be read or is not STAC, `input`, `valid` (false)
  and `error`.
- Of search results in pages, only the page given is validated; `--check-links` checks that its
  `next` page exists.
- URLs are shown with the search parameters `bbox`, `collections`, `datetime`, `ids` and `limit`; the
  values of any others, which could be credentials, are shown as `<redacted>`.

## validate-cog

```sh
terrio validate-cog dem.tif
terrio validate-cog https://example.com/dem.tif --strict --json
```

Checks that a GeoTIFF is a Cloud Optimized GeoTIFF with the checks of rio-cogeo's
`cog_validate`, the rasterio port of GDAL's `validate_cloud_optimized_geotiff.py`, and the same
error and warning messages: a tiled full-resolution image and tiled overviews above 512 pixels,
overviews of increasing decimation, IFDs before the image data (the main one within the first
300 bytes), image data from the smallest overview to the full resolution, no `.ovr` sidecar and
no `KNOWN_INCOMPATIBLE_EDITION=YES`. A large image without overviews is a warning; `--strict` makes
warnings errors. Only headers and chunk offsets are read, so a remote file costs a few range
requests. `--json` adds the IFD and first-block offsets, the overview factors, GDAL's structural
metadata and layout notes (mask IFDs after image data, which do not affect validity). The exit
status is 1 when the file is not a valid COG, as with GDAL's script. The command is also a
read-only MCP tool.

`--profile gdal` selects GDAL 3.13's structural rules: exact main-IFD placement
following the optional structural metadata, source-width tiling threshold above
1024, and overviews ordered by their dimensions. `--full-check auto|yes|no`
checks row-major block order, little-endian size leaders, repeated four-byte
trailers and interleaved masks when the file declares those optimizations. Auto
checks local inputs fully and keeps HTTP/S3 checks to headers and offset arrays;
`yes` explicitly fetches block boundary bytes remotely. No pixels are decoded.
`--full-check yes` requires the GDAL profile. The default profile retains the
existing rio-cogeo behavior.

GDAL COG full checking examines blocks in the main TIFF and its internal overviews.
External `.ovr` sidecars make the report invalid and receive header checks only.
Explicit full checks of URLs can make several boundary requests per stored block;
the cost grows with the number of blocks, so automatic mode leaves them off.
Remote full checks stop with an error after 10,000 boundary read calls (excluding
header/table reads and configured HTTP retries); download larger files to validate
their full layout locally.
Full block validation stops at 1,000 findings and reports the limit; remaining
blocks need not be checked once the file is already invalid.
Full GDAL checks limit total parsed GDAL metadata to 4 MiB per file and XML nesting
to 128 levels. Header-only checks and the default rio-cogeo profile ignore this metadata tag.

```sh
terrio validate-cog dem.tif --profile gdal --full-check yes --json
```

COG validation reads `GDAL_METADATA` only when full GDAL checks run. Full checks reject
metadata XML parse errors and malformed attributes. Local files and byte uploads have no
shared total boundary-read budget; work scales with the stored block arrays. Other VSI
inputs use the conservative remote policy: automatic full checks are off, and explicit
full checks use the 10,000-read budget. This includes ZIP members backed by local archives: the
input is classified by its VSI location, even when resolution extracts it to a temporary
file. This keeps archive validation policy independent of where the archive is stored.

## GeoPackage validation

```sh
terrio gpkg-validate data.gpkg --json
terrio gpkg-validate data.gpkg --full-check --strict
terrio gpkg-validate icu-created.gpkg --unicode-case
```

The pure Rust validator reports `valid`, `complete`, `version`, `errors` (a numeric
core or named extension `requirement` and `message`), `warnings` and
`unsupported_checks`. Exit status is 0 for a valid image, 1 for invalid data or
strict-mode warnings, and 2 when unsupported checks prevent completing validation
(even when another check has already proven the image invalid). Text summaries
identify both invalidity and incompleteness when both apply. Execution errors,
including missing inputs and refusals caused by live sidecars, exit with status 1
and return an error diagnostic rather than a JSON verdict.
The MCP `gpkg-validate` tool is read-only: a completed query returns its structured
verdict with `isError=false`; CLI verdict statuses are appended as diagnostic text.
Execution failures still return `isError=true`.

Checks cover SQLite structure, foreign keys and indexes; GeoPackage core and
extension metadata; geometry WKB; raster tile payloads and registered views.
`--full-check` adds advisory attribute storage, range, length and date checks;
`--strict` makes warnings invalidate the verdict. Stock ASCII case functions are
the default; `--unicode-case` selects Unicode lower/upper/LIKE behavior for images
created with ICU SQLite. NOCASE collation retains SQLite's ASCII behavior.

Native paths and `/vsimem/` images must be closed/checkpointed. Validation reads
the complete database image once, then makes multiple in-memory record passes for
different rule groups. It refuses nonempty WAL or rollback-journal sidecars;
it never checkpoints or modifies the file. Uploaded bytes are supported by the
Rust/Python/JavaScript APIs. Filename requirement 3 applies only to path inputs.

Supported views include projections, filters, DISTINCT, ORDER/LIMIT/OFFSET,
nested views, inner/cross/left/right/full/natural joins and compound SELECTs.
Aggregates, CTEs, subqueries, window functions, extension loading and unimplemented
functions yield an explicitly incomplete verdict. The image stays in memory;
there is no configured input-size ceiling, so reserve memory for the entire file
plus the retained validation state before validating large databases.
Ordinary user rows stream, while metadata, integrity keys, DISTINCT/set values
and sorted candidates are retained. Join views additionally retain all right-hand
input rows, including geometry blobs, once per evaluation. Each join evaluation is
limited to 1,000,000 work units, counting retained right-input rows and candidate
row pairs across all join levels and nested views. A shared 128 MiB budget covers right-input caches, candidate
rows, sorted rows, DISTINCT keys and compound-set working rows, including text/blob
payloads. Key/set reservations are conservative and can exceed the eventual retained
result size; compound reservations last until evaluation ends. A separate 1 GiB
cumulative candidate-copy budget bounds repeated copying of large join payloads,
and is charged before the candidate is constructed. Reservations are released on
success or failure. Exceeding a budget yields an incomplete verdict;
multi-way nested-loop combinations can otherwise grow as the product of row counts.
Inputs are not rescanned for each outer row. Extension/metadata/R-tree/schema rules
that have not evaluated a referenced view, and tile views not evaluated by the tile
validator, are explicitly incomplete. Unsupported schema declarations are also
reported as incomplete, rather than proven SQLite corruption. The same applies to
CHECK/generated expressions outside the implemented expression subset, including
JSON extraction operators. `json_valid` supports SQLite's 1,000-level JSON nesting
limit without constructing a recursive JSON value. LIKE/GLOB matching reuses its
state buffers and refuses estimated work above 10,000,000 units per call, yielding
an incomplete verdict; this includes the cost of character-class ranges.

Checks are stricter than GDAL for some malformed geometry, image and metadata
payloads. See [validation details and known differences](testing.md#geopackage-specification-validation).

## GeoPackage stored tables

```sh
terrio gpkg-tables data.gpkg                                   # the tables, their kinds and columns
terrio gpkg-tables data.gpkg --json                            # ... with each CREATE TABLE statement
terrio gpkg-tables data.gpkg --table gpkg_contents             # the rows, as SQL literals
terrio gpkg-tables data.gpkg --table gpkg_spatial_ref_sys --json --limit 10
```

`gpkg-tables` reads the tables of a GeoPackage, or of any SQLite database, as SQLite stores
them, apart from its vector layers and without SQL: the catalog tables (`gpkg_contents`,
`gpkg_geometry_columns`, `gpkg_spatial_ref_sys`...), extension tables, R-tree shadow tables and
tables no catalog registers. Without `--table` it lists every table of the schema, in its order,
with its kind (`rowid`, `without rowid` or `virtual`) and declared columns; views, indexes and
triggers are not tables. With `--table` it prints the table's rows in rowid order, a row at a
time as they are read: the rowid, then a value for each column.

Values keep their SQLite storage class, as SQLite's `SELECT *` gives them and `typeof()` reports
them: NULL, 64-bit signed integers, reals, text and blobs, not converted to vector field types.
Text output writes them as SQL literals (`NULL`, `42`, `1.0`, `'it''s'`, `X'00FF'`, an
infinity as `9.0e+999`), a control character, line separator or bidirectional override in text as
`char(N)` (`'a'||char(10)||'b'`) and in a table or column name as `\u{N}`, so that each row is one
line and database content sends no terminal escapes. JSON output writes integers as JSON integers, reals as JSON numbers
with a fraction or an exponent (an infinity as `{"real": "inf"}`), text as strings and blobs as
`{"blob": "<hex>"}`. The integers are exact in the text; a parser that reads JSON numbers as
doubles, such as JavaScript's `JSON.parse`, rounds those past 2^53 (the JavaScript binding gives
them as `BigInt`). As SQLite reads them:

- The `INTEGER PRIMARY KEY` column, which SQLite stores as NULL, holds the rowid.
- A real stored as an integer in a column of REAL affinity reads as a real (`1.0`, not `1`).
- A stored REAL NaN reads as NULL.
- Text is decoded from the database's encoding (UTF-8, UTF-16le or UTF-16be, from the header);
  text that is not valid in it is an error, not replaced.
- A row stored before `ALTER TABLE ADD COLUMN` added columns gets their declared default,
  converted to the column's affinity. A real default of a column of TEXT affinity, which SQLite
  formats as text in its own way, is an error.

Reads are bounded, each limit checked before the work or allocation it bounds, and going past one
is an error naming it: `--max-schema-bytes` (the schema read at open, 16 MiB),
`--max-record-bytes` (one stored row, checked before its overflow pages are read, 64 MiB),
`--max-row-bytes` (what a decoded row allocates, 128 MiB), `--max-rows` (10,000,000) and
`--max-total-bytes` (the stored bytes of the rows read, 1 GiB). `--limit N` prints the first `N`
rows and stops without an error. Rows printed before an error stay printed, and the command then
fails; with `--json` the output is closed with an `"error"` member naming it, so it still parses.

`WITHOUT ROWID` tables, virtual tables (R-tree indexes among them) and tables with generated
columns are listed, but their rows are refused: their records are not laid out as a rowid table's.
A local file is read as one version of it: a pending write-ahead log is refused, as terrio's other
GeoPackage readers refuse it, and so is a rollback journal with a valid header, which the vector
reader instead rolls back in memory (only the journal's header is read, so a leftover journal with
no pages to roll back is refused too; open the file with SQLite to clear it), and a change to the
file while it is read (its length, modification or status-change time) fails the read. A file
renamed over the path is never read in its place, but replacing the file can change the opened
one's status-change time, which then fails the read too.
Remote files (`https://`, `s3://`, `gs://`, `az://`) are read in place by range requests, and a
response showing another `ETag` or `Last-Modified` than the open's fails the read (a server that
sends neither, or leaves one out, is not checked); a remote `-wal` is not looked for. `/vsimem/` files are read as they are. The MCP `gpkg-tables` tool is read-only;
MCP clips a tool's output at 100 KB, so pass `--limit` to read a large table's rows through it as
whole JSON.

## convert

```sh
terrio convert INPUT OUTPUT [-f FORMAT] [options]
```

COG conversion that streams strips uses [temporary tile spools](#mosaic) beside the output;
`TERRIO_TMPDIR` or `CPL_TMPDIR` selects another directory.

A GeoTIFF or COG written in strips (by `convert`, `translate`, `warp`, `dem`, `mosaic`, `create-raster`, `neighbors`, `enhance` or `pansharpen`), and a GeoJSON, GeoJSON text sequence, CSV, GeoPackage or GeoParquet file written as a stream (by `convert` or a per-feature [vector geometry command](#vector-geometry-commands), without `--append`, or `--overwrite` of a GeoPackage or a `.json` file), over a file that is already there goes to a temporary file beside it, which takes its place once written, so that a command that fails leaves that file (and the `.aux.xml` of a raster) as it was (it needs room for both files). The new file has the permissions of the old one, not its ACLs or other extended attributes. A process killed between the replacement of the raster and that of the `.aux.xml` can leave the new raster with the old sidecar. One killed earlier leaves the hidden temporary file (`.NAME.terrio-*.tmp`), which can be deleted. A file mounted on its own (into a container, for example) cannot be replaced: the finished file is copied into it, and if that copy fails, the finished file stays beside it under its temporary name, which the error gives. An empty file, a file with other hard links, one whose owner or group the new file cannot take, and one in a folder where no file can be created are written in place, and a failure loses them. On Windows, a file with other hard links is replaced, and the other links keep the old content.

A COG converted from a GeoTIFF or COG that has overviews copies them, as `gdal_translate -of COG`
does (`OVERVIEWS=AUTO`, the default): the overviews keep the source's sizes and pixels, and the
`OVERVIEW_RESAMPLING` it was made with, instead of being computed again with the COG's cubic
resampling; their masks are copied too. They are copied a strip of rows at a time, like the
image, for a local source written to another file; a conversion over the source file itself or
from a remote source holds an unmasked raster whole as it always has and the copied overviews
with it (about a third more for halved levels) when they fit in memory, and otherwise computes
overviews with a warning (`FORCE_USE_EXISTING` refuses). The `OVERVIEWS` creation option takes GDAL's values: `AUTO` (copy the source's overviews
if it has some, else compute them), `IGNORE_EXISTING` (always compute them), `FORCE_USE_EXISTING`
(copy them, and write none for a source without) and `NONE` (write none). `OVERVIEW_COUNT=N`
keeps the first `N` levels of the source's. The overview resampling options do not apply to
copied overviews, as in GDAL; `OVERVIEW_RESAMPLING=AREA_MATCHED` computes its own. With
`--srcwin`, `--overview` or `-t_srs` the source has no overviews to give, as in GDAL. A source
whose mask has no mask of its own on its overviews (GDAL then generates the mask pyramid from the
whole mask) is read whole to copy them, when it is a local file small enough to be held; larger
ones, and other sources, get computed overviews with a warning (`FORCE_USE_EXISTING` refuses), as does a
masked source converted over its own file or from a remote source (its overview masks are copied in rows, which a whole-raster write cannot do); an unmasked one converted over its own file or from a remote source copies them when they fit in memory. `translate` copies
none of the masks of overviews: a masked source gets computed overviews without a warning, as
before this copy existed, and an unmasked one whose overviews have masks gets computed ones with a warning
(`FORCE_USE_EXISTING` refuses both, unless `OVERVIEW_COUNT=0` asks for none).
A source that is not a GeoTIFF or COG gets computed overviews, silently (`FORCE_USE_EXISTING` then
writes none, with a warning).

| Option | Applies to | Meaning |
|---|---|---|
| `-f`, `--format`, `--of` | both | Output driver short name (`GTiff`, `COG`, `GPKG`, `ESRI Shapefile`...) |
| `--t-srs CRS` | both | Reproject. A whole raster keeps its metadata items as in `terrio warp`; with `--srcwin` or `--overview`, dataset metadata items are dropped and only band metadata items are kept |
| `--ct-opt KEY=VALUE` | both | Coordinate operation options (`ALLOW_BALLPARK=NO`, `ONLY_BEST=YES`, `PROMOTE_TO_3D=YES`) |
| `--compress`, `--tile-size`, `--bigtiff` | rasters | GeoTIFF/COG creation options |
| `--srcwin X Y W H`, `--overview N` | rasters | Read a window or an overview level |
| `-l`, `--layer` | vectors | Only these layers |
| `--where EXPR` | vectors | OGR SQL attribute filter |
| `--spat XMIN YMIN XMAX YMAX`, `--spat-srs` | vectors | Spatial filter |
| `--select FIELDS`, `--limit N` | vectors | Fields to keep, number of features |
| `--sql STATEMENT` | vectors | `SELECT ... FROM ... WHERE ... ORDER BY ... LIMIT` |
| `--nln NAME`, `--nlt TYPE` | vectors | New layer name, geometry type (`PROMOTE_TO_MULTI`...; `NONE` drops the geometry) |
| `--explodecollections` | vectors | One feature per part |
| `--simplify TOL`, `--segmentize MAX_LEN` | vectors | Simplify geometries or bound segment lengths before reprojection |
| `--s-srs`, `--a-srs` | vectors | Override or assign the CRS |
| `--append`, `--overwrite` | vectors, rasters (`--append`) | Add to or replace layers of an existing GeoPackage or vector tile archive (`--overwrite` replaces a file of a format that holds one layer whole); add a raster to a PMTiles or MBTiles archive of image tiles |
| `--preserve-fid` | GeoPackage vectors | Use parsed feature IDs, including reader-generated IDs, as primary keys |
| `--oo KEY=VALUE` | vectors | Open options (`X_POSSIBLE_NAMES=...` for CSV/XLSX; `HEADERS`, `FIELD_TYPES`, `HEADER_ROWS`, `FIRST_ROW`, `RANGE` for XLSX; `ZOOM_LEVEL`, `CLIP` for tiles; `WFS_*`; `SWAP_COORDINATES`, `INVERT_AXIS_ORDER_IF_LAT_LONG`, `GML_FIELDTYPES`, `XSD` for GML; `DATETIME`, `CRS`, `PAGE_SIZE`, `IGNORE_SCHEMA` and `OAPIF_*` limits for OAPIF...) |
| `--lco KEY=VALUE` | vectors | Layer creation options (`RFC7946=YES` for GeoJSON; `GEOMETRY=AS_WKT\|AS_XY\|AS_EWKT` for CSV, where `AS_EWKT` is terrio's `SRID=<EPSG>;WKT`; `GEOMETRY=AS_XY\|AS_WKT\|NONE`, `HEADER_STYLE=BOLD`, `FREEZE_HEADER=YES`, `AUTOFILTER=YES`, `COLUMN_WIDTH=AUTO\|<n>`, `DATE_FORMAT`, `DATETIME_FORMAT`, `CREATION_TIME` for XLSX; `FID=NAME`, the primary key column, for GeoPackage; `SRSNAME_FORMAT=SHORT\|OGC_URN\|OGC_URL` and `COMPOUND_CURVE=COMPOSITE_CURVE\|CURVE` for GML; `COMPRESSION=NONE\|SNAPPY\|GZIP\|BROTLI\|ZSTD\|LZ4_RAW\|LZ4_HADOOP` (`ZSTD` in every build; levels outside -7 to 4 are written at the nearest of them without the `libzstd` feature), `COMPRESSION_LEVEL`, `ROW_GROUP_SIZE`, `GEOMETRY_ENCODING=WKB\|GEOARROW\|GEOARROW_INTERLEAVED`, `SORT_BY_BBOX=YES` (Hilbert order, whole layer in memory), `GEOMETRY_NAME`, `WRITE_COVERING_BBOX=YES\|NO\|AUTO`, `COVERING_BBOX_NAME` and `USE_PARQUET_GEO_TYPES=AUTO\|NO\|YES\|ONLY` and `GEOPARQUET_VERSION=AUTO\|1.1\|2.0` for GeoParquet; `SPATIAL_INDEX=NO`, `TITLE` and `DESCRIPTION` for FlatGeobuf...) |
| `--co KEY=VALUE` | rasters | Creation options (GeoTIFF and COG: `ZLEVEL`, `ZSTD_LEVEL`...; COG: `LEVEL`; PNG: `ZLEVEL`; Zarr; netCDF: `FORMAT=NC4`, `COMPRESS=DEFLATE`, `ZLEVEL`, `CHUNKING`; PMTiles and MBTiles: `TILE_FORMAT=WEBP`...) |
| `--metadata KEY=VALUE`, `--mo KEY=VALUE` | GeoTIFF/COG rasters | Dataset metadata items set over the raster's own (`gdal_translate -mo`; repeatable, last value wins; `AREA_OR_POINT` sets the raster type) |
| `--minzoom N`, `--maxzoom N` | both | Zoom levels of PMTiles, MBTiles and MVT outputs |
| `--kmz-resource PATH[=FILE]` | vectors | Pack an icon or companion file into a KMZ archive |
| `--cityjson-version 1.1\|2.0` | vectors | CityJSON output version (default `2.0`) |
| `--citygml-version 2.0\|3.0`, `--citygml-lod0-surface footprint\|roof-edge` | vectors | CityGML output version (default `3.0`) and 2.0 LoD 0 building surface |

`terrio convert points.geojson points.gpkg --preserve-fid` uses the IDs read into
the features, including reader-generated IDs. GeoJSON features with missing, negative or non-integer IDs
receive zero-based positions; if any ID is a string, the reader uses positions for the entire
collection. These cases can differ from `ogr2ogr -preserve_fid` and can collide with explicit
numeric IDs. Original string and negative GeoJSON IDs are not recovered by the writer.
IDs must be unique. A conflicting `fid` attribute or an ID already
present during `--append` causes an error. See the [GeoPackage write options](rust.md#writing)
for the key rules and how readers handle absent source IDs.

One `--append` or `--overwrite` of a file runs at a time: another started meanwhile fails without
changing the file, and can be run again. A lock on a hidden file beside the output
(`.NAME.terrio-lock`, removed at the end) tells them apart; in a folder where it cannot be created,
runs are not kept apart, and changes made at the same time can be lost.

CityJSON output defaults to 2.0. Select 1.1 with `--cityjson-version 1.1`; use
`.city.json`/`.cityjson` or `--format CityJSON`. See [CityJSON](formats.md#cityjson)
for the flat model and coordinate quantization limits.

CityGML output defaults to 3.0. Use `--citygml-version 2.0` for 2.0; a `.citygml`
filename selects this native writer. For `.gml`, also use `--format CityGML`.
For an unclassified 2.0 building LoD 0 surface, choose
`--citygml-lod0-surface footprint` or `roof-edge`; native source hints take precedence.
Native class/LoD/geometry restrictions are checked before the output is written.
The flat view writes native geometry and generic JSON annotations; solids,
appearance and implicit templates are not reconstructed.

GeoTIFF/COG WebP output accepts `--compress WEBP --co WEBP_LOSSLESS=YES` or
`--co WEBP_LEVEL=0..100` for lossy quality. Supported inputs are Byte RGB/RGBA;
alpha is retained losslessly.
`QUALITY` aliases WebP quality (0–100) or JPEG quality (1–100).
`JPEG_QUALITY` always accepts 1–100. For compatibility, quality keys are validated
even when an unrelated codec ignores them. Invalid `WEBP_LOSSLESS` values are
rejected; accepted booleans are `YES/NO`, `TRUE/FALSE`, `ON/OFF`, and `1/0`.

Tile archives (PMTiles, MBTiles, MVT) take `--oo ZOOM_LEVEL=N` and `--oo CLIP=NO` as inputs; see
[Formats](formats.md#tile-archives). HEC-RAS geometry and plan files take the HECRAS options
(`CELL_SUMMARIES`, `CELL_SERIES` with `TIME_STEP`, `XS_RESULTS`, ...; see [HEC-RAS](hecras.md)):

```sh
terrio convert BaldEagleDamBrk.p03.hdf cells.gpkg -l mesh_cells \
  --oo "CELL_SUMMARIES=Maximum Water Surface" --oo "CELL_SERIES=Water Surface" --oo TIME_STEP=12
```

Point clouds (LAS, LAZ, COPC, EPT, PLY, E57) convert to LAS, LAZ, COPC, PLY, E57, an EPT
dataset (an output named `ept.json`, `--ept-data-type laszip|binary|zstandard`) or a vector
layer of points, with `--bounds`, `--z-range`, `--class`, `--returns`, `--max-level`,
`--resolution`, `--max-points`, `--t-srs`, `--a-srs`, `--point-format`, `--las-version`,
`--scale`, `--offset` and `--dims`; see [Point Clouds](point-clouds.md).

Vector layers convert as streams, a chunk of features at a time, when the input is a local
GeoPackage, FlatGeobuf, GeoParquet, Shapefile, GeoJSON, GeoJSONSeq, CSV or OpenStreetMap PBF
file, the output a GeoPackage, FlatGeobuf, GeoParquet, Shapefile, GeoJSON, GeoJSONSeq or CSV
file other than the input, none of `--sql`, `--append` or `--preserve-fid` is given, nor `--overwrite` for
a GeoPackage, a Shapefile, a `.json` file or a file not named as its format (`-f GeoJSON out.tmp`), and `--lco`
gives only CSV and GeoJSON options: memory stays bounded whatever the size of the layer (a
15-million-polygon, 3.8 GB GeoPackage converts to GeoParquet in 192 MB, as `ogr2ogr` does in
169 MB). Several layers go to a GeoPackage one after another; the other formats hold one layer,
chosen with `-l`. OpenStreetMap PBF files stream when sorted by type then id, as osmium,
Geofabrik and the planet files are: only the nodes (about 6 bytes each) and the ways relations
use are kept (Colorado's 385 MB extract converts to a GeoPackage in 19 s and 1.5 GB, where
`ogr2ogr` takes 44 s and 0.45 GB). The other conversions read the layers whole.
`--preserve-fid` buffers features for layer-wide ID validation and sorting. See
[Formats](formats.md#vectors).

The `--where` language supports comparisons, `AND`/`OR`/`NOT`, parentheses, `IN`, `LIKE`/`ILIKE`,
`IS [NOT] NULL`, `BETWEEN`, arithmetic, `||` and `FID`, with OGR SQL's null semantics.

## dataset-copy, dataset-rename, dataset-delete, dataset-files

```sh
terrio dataset-files scene.tif --json
terrio dataset-copy scene.tif backup/scene.tif
terrio dataset-rename countries.shp countries-new.shp
terrio dataset-delete obsolete.tif obsolete.shp
```

These commands manage encoded datasets and their companion files without conversion. The
destination is an exact dataset name. Existing destinations and companion collisions
require `--overwrite`; replacing a dataset removes obsolete companions. `--input-format`
(alias `--format`) restricts the source driver. `--json` returns the driver, affected
files and copied bytes. `dataset-files` lists owned files and a directory flag.

Shapefile and MapInfo components, raw raster headers, world files, RPCs, PAM metadata,
overviews and masks are included when present. Raster-only companions are not assigned
to vector files. Zarr, Arc/Info grids and vector directory datasets (including whole MVT
pyramids) are handled as trees. A recognized Zarr or Arc/Info grid directory owns its
complete subtree: copying, renaming or deleting it includes every entry, even user-added
files. Store unrelated files outside these dataset roots. A Shapefile, MapInfo or CSV
directory is accepted only when every entry belongs to that driver's datasets;
directories containing unrelated files or subdirectories are refused. Select individual
dataset files in a mixed directory. Unrelated siblings of individual dataset files are
retained. TIFF world files are used only without an embedded transform. CSV `.prj` files
are preserved: GDAL 3.13.3 uses these CRSs but omits them from `GetFileList` and loses
them during dataset copy. Basename companions such as `.prj` and `.hdr` can be shared by
distinct recognized primary files. Rename, deletion and replacement refuse such a
companion while another same-basename owner remains. A batch deletion may include all
owners; copying may read a shared companion without changing its original.

Directory recognition parses complete Zarr marker and MVT metadata JSON, checking
fields at the top level rather than matching text in a fixed prefix. Unknown fields
are skipped while streaming. Large metadata files are read in full; tile payloads
are not decoded for inventory.

VRT copies and renames copy referenced assets with regular corresponding basenames,
confined by default to the original source directory tree. Native links and all entries
of referenced directory datasets are checked before mutation. Remote URL paths with
percent-encoded slashes are refused by default: server handling of those bytes cannot
establish directory confinement. Trusted callers can use the same explicit external-reference
opt-in for such paths. Non-raw references must
identify a supported dataset; arbitrary files are accepted only as explicit raw-band
data. Virtual keys with dot segments are refused by default. Use
`--allow-external-references` only for trusted VRTs that need assets outside that tree,
such as a local VRT referencing an HTTP raster. The same option is
`allow_external_references` in Rust/Python and `allowExternalReferences` in JavaScript.
MCP exposes the same opt-in: a client enabling it is explicitly trusting the VRT
references and permitting access beyond the source tree. MCP clients must not enable it
for untrusted VRTs. Source references are rewritten to the new names. Rename moves the
owned definition but preserves original dependencies so other datasets can keep using
them; copied payloads count toward reported bytes, including for same-filesystem VRT
renames. VRT/GML bytes are preserved when no reference needs rebasing. GML schema
locations and Idrisi/ERS header references are also updated. Text header rewrites
preserve opaque non-reference bytes and CRLF/LF line endings; file-reference values
themselves must be UTF-8. Irregular basenames are
refused before mutation, as in GDAL. VRT graph traversal reuses completed inventories
and permits at most 128 nested definitions; definitions are held in memory. GML
definitions are also read and parsed in full when preparing a transfer, even when no
reference changes. Original bytes, decoded text and a serialized output buffer can
coexist, so peak memory can be several times the definition size and can expand with
text encoding; there is no fixed memory bound for these definitions. Shared-companion
safety checks scan the parent directory for each
input with companions; large batches in one directory can incur quadratic preflight
work. A file used both as file-bearing metadata and raw VRT pixels is refused if
rewriting would change those pixels. VRT deletion removes the definition and its owned
companions, retaining referenced rasters.
VRT source filenames preserve trailing whitespace and leading whitespace encoded with
character references or CDATA, matching GDAL. Rewritten references encode leading
whitespace so it remains part of the filename. Native raster paths also retain edge
whitespace rather than silently opening a different file. Obsolete companion links,
including dangling links, are staged and unlinked during overwrite without following
them; destinations receiving new content continue to refuse symbolic links.

Dataset file management refuses MVT trees containing entries outside `metadata.json` and
numeric `z/x/y.pbf` or `z/x/y.mvt` tile paths. Relative GML schema references must
belong to the inventoried file set so they can be rebased; external absolute URIs remain
unchanged.

Windows native destinations with case-equivalent names are refused during preflight.
Installation also checks actual destination entries on every platform, rolling back if
the filesystem aliases two components instead of silently replacing one.

All inputs and destinations are checked before staging files. Source aliases,
overlapping directory trees, protected roots, read-only mutations and file/directory
collisions are refused. Failed staging or installation attempts restore the original
paths; failed rollback returns an error identifying recovery files. After installation
commits, cleanup failures return success with leftover staged paths in `recovery_files`.
A failed stat skips deletion and reports that path, since guessing whether a cloud
object is a directory could delete a broader prefix.
The CLI reports these leftovers on stderr as well as in JSON. An empty list means
cleanup completed. Batch deletion includes the shared cleanup list in each report. An
existing destination must have a successful inventory, including with overwrite; an
unknown or corrupt destination is refused. Source and destination trees must not be
changed concurrently. Native renames preserve symlink text, so relative links must
remain meaningful at their destination; links cannot be renamed across filesystems.
Overlapping input directory/component sets are refused because they cannot be staged
independently. Multiple file or object operations do not provide a filesystem-wide or
object-store transaction.

Local and VSI locations follow `terrio vsi`: memory and writable cloud stores support
mutation; HTTP and archive members are copy sources only. WebAssembly operates on
`/vsimem/` datasets and archive members, with no native files or signed cloud writes.
Owned-file queries and deletion do not open VRT references, which may be missing.
Archive TIFF tag discovery uses a 16 KiB member cache. Stored ZIP members are read by
range; compressed members stream and discard preceding bytes when seeking. Partial
metadata inventories do not validate the whole-member CRC; complete copies still use the
normal archive extractor and its integrity checks. MCP exposes all four commands; only
`dataset-files` is marked read-only. JSON and text reports redact URL credentials. Byte
counts exclude backup/rollback work; native same-filesystem and memory file moves copy
no payload bytes.



Destructive operations refuse a same-stem sibling whose inventory fails: its possible
companion ownership cannot be established safely. Repair or move that sibling first.

## vsi

```sh
terrio vsi list -lR s3://bucket/prefix                 # gdal vsi list (ls)
terrio vsi list -R --depth 2 -f json --tree /vsizip/data.zip
terrio vsi copy -r data/ s3://bucket/prefix            # gdal vsi copy (cp)
terrio vsi copy /vsizip//vsicurl/https://host/a.zip/a.shp .
terrio vsi sync -r --strategy ETag data/ s3://bucket/prefix   # gdal vsi sync
terrio vsi move s3://bucket/old s3://bucket/new        # gdal vsi move (mv, ren, rename)
terrio vsi delete -r s3://bucket/prefix                # gdal vsi delete (rm, rmdir, del)
terrio vsi sozip create -j big.gpkg big.gpkg.zip         # gdal vsi sozip (see below)
```

File management across locations, as GDAL's `gdal vsi` commands do on its virtual file systems:

| Location | Forms | list | read | write, delete |
|---|---|---|---|---|
| Local files | `dir/file` | yes | yes | yes |
| In memory | `/vsimem/dir/file` | yes | yes | yes (within one process: Python, JavaScript) |
| Amazon S3, S3-compatible services | `s3://bucket/key`, `/vsis3/` | yes | yes | yes, signed (see [Remote Data](remote-data.md)) |
| Google Cloud Storage | `gs://bucket/key`, `/vsigs/` | public buckets | yes | no: use its S3-compatible API (`s3://` with `AWS_S3_ENDPOINT=https://storage.googleapis.com` and HMAC keys) |
| Azure Blob Storage | `az://container/blob`, `/vsiaz/` | yes | yes | with a SAS token (`AZURE_STORAGE_SAS_TOKEN`) |
| HTTP(S) | `https://...`, `/vsicurl/` | from an HTML index page (Apache, nginx) | yes | no |
| Zip archives | `/vsizip/a.zip/dir`, also `.kmz`, `.shz`; nested in remote locations | yes | yes | no |
| Tar archives | `/vsitar/a.tar`, `.tar.gz`, `.tgz` | yes | yes | no |

`list` prints a directory's entries (a file lists as itself), directories before what they hold
and siblings by name; `-l` adds permissions, size and date as `ls -l` (and `gdal vsi list -l`)
print them, `-R` recurses (`--depth N` levels), `--abs` prints absolute paths, `-f json` prints
GDAL's JSON (names, or with `-l` objects with `name`, `type`, `size`,
`last_modification_date`, `permissions`, and `etag` for objects), `--tree` nests it. An object
store with unlimited depth is listed recursively in one paged listing (1,000 keys per request on S3). Finite depths use delimiter listings only down to the requested levels, including JavaScript `listUrl`. Remote zip archives are listed by range requests: the archive's end and central
directory, about 32 KB for Natural Earth's 4.9 MB `ne_10m_admin_0_countries.zip`; tar archives
by seeking from header to header. For an archive URL with a query string, braces keep the
query attached to the archive, for example
`/vsizip/{/vsicurl/https://host/data.zip?sig=TOKEN}/dir/member.tif`.

`copy SRC DST` copies a file to `DST`, or into it when `DST` is an existing directory (or ends
with `/`; a local destination directory named this way must already exist); a directory needs `-r` and is copied as `DST`, or into an existing `DST` as
`DST/<name>`, as GDAL does. `--skip-errors` goes on past the files that fail, reporting them.
Copies within S3 are server-side (`x-amz-copy-source`), uploads are single `PUT`s up to 5 GiB and are sent in parts above,
and other remote copies go through a temporary file. Local files are written to a temporary file
renamed into place, so a failed copy leaves an existing target as it was.

`sync SRC DST` copies the files that are missing or out of date in `DST` and deletes nothing; a
source directory ending with `/` is synchronized into `DST`, without one as `DST/<name>`
(rsync's convention, as GDAL's). `--strategy timestamp` (the default) copies when the sizes differ
or the source is newer; `ETag` compares entity tags, or a local file's MD5 with an S3 object's
(single-part uploads; multipart entity tags fall back to `timestamp`); `overwrite` always copies.

`move SRC DST` renames on one local file system; elsewhere it copies, then deletes the source only
once all of it was copied. `delete PATH` deletes a file; `-r` deletes a directory and what it
holds.

Safety: `delete` and `move` refuse an empty path, a file system root, the home directory, the
current directory or one of its parents, the root of `/vsimem/`, a whole bucket or container,
and archive and HTTP locations. Recursive deletion never follows symbolic links (the links are
deleted), checks that every directory it enters is below the path given, and on object stores
deletes only the keys below `prefix/` (not `prefix2/...`). Like GDAL 3.13.3, recursive object-store deletion preserves an exact object named `prefix`, even when it coexists with `prefix/` children; delete that exact object without `-r`. Recursive deletion of a lone object fails because there is no directory prefix to remove. `copy`, `sync` and `move` refuse to
copy a directory into itself.
Local recursive removal uses the standard library's symlink-race-protected removal on
Linux, macOS and Windows. Counting makes a discovery pass before the removal pass;
`deleted` reflects that discovery count, which requires an unchanged tree to be exact.

`-q` prints nothing, `--json` prints what was done (`copied`, `bytes`, `unchanged`, `deleted`,
`errors`), `--stats` the HTTP requests, and the bytes received and sent.

VSI moves replace existing destination files, as GDAL does, and refuse existing
destination directories. Local filesystem renames preserve native links and names;
copy-delete moves between stores or filesystems refuse symbolic links and non-UTF-8
entries before copying. Keep the source unchanged during a copy-delete move.

Recursive extraction and copy reject parent traversal, Windows drive-style child
names from archives or remote/memory listings (on all platforms for portable paths), and symlinks escaping the output root. Local-to-local copies on Unix preserve legal colons and backslashes in file names. Tar and tar.gz copies and sync stream payloads in one pass after discovery. ZIP
central directories are indexed once per operation with a bounded read buffer.
Local file writes sync the temporary file before renaming it into place; many small files
therefore pay one file sync each. Containment checks resolve the root and existing target
ancestors per entry, retaining current filesystem-state checks at that cost. File sync does
not include a directory sync and is not a complete power-loss durability guarantee.
Tar listings expose regular files and directories; copying a tar link or other unsupported
entry fails, or records an error with `--skip-errors`. Untimed memory targets are compared
by content during sync. Local atomic writes follow destination
symlinks and preserve mode bits, while replacement detaches hard links and does not
preserve ownership, ACLs or extended attributes.

HTTP directory listings reject index pages larger than 4 MiB and stop with an error
at the object-listing page budget. Binary HTTP responses are not read as index
pages. Recursive copy/sync refuses nested directory symlinks rather than silently creating
an empty directory; `--skip-errors` records the refusal in its error report.

Bucket/container roots are synthetic directories across S3, GCS and Azure URL forms;
`stat` does not verify their existence or access. Listing performs that verification.
Recursive deletes stop at the first failure (on S3, after the first failing batch of up to
1,000 keys, all of which were attempted) and can leave a partially deleted tree or prefix;
the error does not include a partial deletion count. Inspect the remaining entries before retrying.
A plain HTTP URL is first requested for one byte when it is copied, synchronized or described
without a trailing `/`: a response typed other than HTML is a file, so a copy uses two
requests (that probe and the payload GET), also from servers that ignore `Range`. An HTML or
untyped response, or a missing one, is then probed as an index page (a bounded 4096-byte sniff
of `URL/`), so an untyped file copy uses three requests; a directory named without its `/`
costs that one extra request. Listings, and URLs ending with `/`, fetch the index page first.
On a server that has both an object `dir` typed other than HTML and an index page at `dir/`
(possible with object-store-backed HTTP), `dir` names the object, as in GDAL; `dir/` names
the directory.
A server may send additional bytes before the sniff connection closes; `--stats` counts bytes
consumed by Terrio, not packets on the wire. The requests of one command share connections
(and TLS sessions) to a host, and a remote archive's members are read through one reader and
its block cache.
Credential-bearing URL queries are redacted in diagnostics and listing names.
VSI mutation/listing operations require complete object-store listings; capped
read-only subdirectory discovery retains its existing warning and partial results
for readers such as Zarr.

Recursive object-store listings include directories implied by keys; GDAL omits those implied
directory entries. `--skip-errors` continues copying but exits nonzero when any files fail.
Signed S3 uploads of local files up to 8 MiB read them once, into memory, to calculate their
SHA-256 and send them, with the payload hash signed. Larger local files sent over HTTPS are
signed with `x-amz-content-sha256: UNSIGNED-PAYLOAD`, as the AWS SDKs sign S3 uploads over
HTTPS, and read once, streaming the body (a retried, redirected or re-routed request sends it
again): the signature then covers the request's headers but not its body, which TLS protects in
transit (no extra checksum header is sent, since one would need another pass over the file).
Without a payload hash, the service cannot tell that a file changed while it was sent, so its
size and modification time are compared before and after the upload, which fails if they
differ. This is best effort: a same-size change within the file system's timestamp resolution
is not detected. An S3-compatible service that refuses `UNSIGNED-PAYLOAD` rejects these
uploads; send them over HTTP to keep the payload signed, only over a trusted connection: plain
HTTP does not encrypt the request body or headers, including `x-amz-security-token` for
temporary credentials. Over plain HTTP (`AWS_HTTPS=NO`, or an
`http://` `AWS_S3_ENDPOINT`; an endpoint given with `https://` keeps HTTPS whatever `AWS_HTTPS`
says), larger files keep a signed payload hash and are read once to calculate it and once to
send the body (twice the file size in local reads). Uploads staged through a temporary file
(from remote, in-memory or archive sources) are hashed as they are staged, read once and signed
over their payload. ETag sync can add a separate MD5 pass.
Recursive S3 deletion sends up to 1,000 keys per `DeleteObjects` request, directory markers
only once the objects are deleted, reporting the first key the service could not delete; a
service that answers that it does not implement it (405, 501, or 400 `NotImplemented`) is sent
one `DELETE` per key, as are keys with control characters, which XML cannot carry, between the
batches around them. Azure blobs are deleted one request each.

Differences from GDAL (checked with 3.13.3): entries are sorted (GDAL prints local directories in the order
the file system returns them); dates are UTC (a zip member's date is its stored DOS time, as
GDAL prints it); HTTP index names stay percent-encoded, as GDAL keeps them. Not supported:
`sync -j/--num-threads` (requests are sequential), copies within S3 of objects over 5 GiB, Azure
shared-key authentication, writing to Google Cloud Storage's own API, empty directory
creation on destinations that cannot represent them (local directories are supported; S3 uses marker keys), progress bars, and the virtual file
systems `/vsigzip/`, `/vsi7z/`, `/vsirar/`, `/vsiswift/`, `/vsioss/`, `/vsiadls/`, `/vsihdfs/`
and `/vsiwebhdfs/`.

Byte copies and copy-delete moves refuse pipes, sockets and devices. Recursive copies with
`--skip-errors` report those entries and continue with regular files. ZIP member names retain
valid UTF-8; unflagged non-UTF-8 legacy names are decoded as CP437 into Unicode. GDAL can instead emit
raw non-UTF-8 bytes for those names.


### vsi sozip

```sh
terrio vsi sozip create -j roads.gpkg dem.tif data.zip        # gdal vsi sozip create
terrio vsi sozip create -r --enable-sozip yes --sozip-chunk-size 64K dir/ data.zip
terrio vsi sozip optimize plain.zip seek.zip                  # gdal vsi sozip optimize
terrio vsi sozip list /vsicurl/https://host/data.zip          # gdal vsi sozip list
terrio vsi sozip validate -v data.zip                         # gdal vsi sozip validate
```

Seek-Optimized ZIP (SOZip index version 1): a Deflate member compressed in independent chunks, with a hidden
index (`.name.sozip.idx`) of their offsets, so that readers can start decompressing anywhere.
`create` adds files (directories with `-r`; `-j` drops their directories) to a new archive, or to
an existing one unless `--overwrite`; `--enable-sozip auto` (the default) seek-optimizes files of
at least `--sozip-min-file-size` (1 MB), `yes` every file larger than a chunk
(`--sozip-chunk-size`, 32 KB), `no` none; `--content-type` stores GDAL's `KV` property. Inputs
can be any location `vsi` reads; outputs are local or `/vsimem/`. `optimize` rewrites an archive's
members. `list` prints GDAL's table (`--json` for JSON); `validate` decompresses every member
and checks its CRC-32, each index's header against its member and its offsets, and that every
chunk decompresses on its own; it exits with status 1 when the archive is not valid.

GeoTIFFs in a zip archive are read in place when stored or seek-optimized: `terrio info` and
window reads of `/vsizip/archive.zip/dem.tif` (or of a remote archive, by range requests) read
only the chunks they need instead of extracting the archive. Other members, and other formats,
are extracted to a temporary directory first. ZIP readers reopen independently for parallel
TIFF decoding while sharing remote range caches. Native ZIP-member raster exports stream
strips and treat the containing archive as an input when checking overwrite aliases.
Random reads check requested chunk structure; they do not read the whole member to check its
CRC-32. Use `vsi sozip validate` for the complete checksum and independent-chunk checks.

GDAL 3.13.3's `sozip optimize` also adds the input archive itself to its output (a bug); terrio
does not. Native creation and optimization stream to an atomic temporary output; compressed
payload spools spill to disk after 64 MiB even when the source size was unknown. Central
records and writer chunk offsets remain in memory. `/vsimem/` output size bounds its memory
use. Validation streams every member, and index tables are checked with a fixed buffer and
read by offset when needed. Lazy readers retain a 64 KiB decoded window and decoder state,
including for large chunk sizes. `list` performs index header/offset checks; only `validate`
checks every independent compressed chunk. Optimization preserves member names verbatim,
including unsafe paths present in an input archive; extraction enforces its own path checks.
Create-only options (`recursive`, `junk_paths`, `content_type`) are rejected by optimize. Not supported: `sozip create` progress bars
and multithreaded compression.

Create accepts existing empty placeholders as new archives. Append copies every
payload byte before the old central directory into the replacement,
then rewrites central records: adding a small file costs a full archive rewrite. The
central records and prefix come from one retained input handle/snapshot; detected native
file changes abort publication, and in-memory append uses a version-checked replacement.
Unix appends hold an advisory exclusive archive lock through flush, sync and publication;
other append attempts fail while that lock is held. Writers that ignore advisory locks
and non-Unix native writers are not serialized. A destination that was initially absent
is published only if it remains absent, including in-memory destinations.
Recursive creation enumerates inputs before opening the temporary output and excludes
an existing output from its own input tree. Remote member names omit URL userinfo,
queries and fragments. Auto chunking uses streamed length even without a size hint.
Its provisional full-flush boundaries reset the compression dictionary even for members
below the indexing threshold. On the real 11,146,182-byte Natural Earth places DBF, with
a threshold above its size, Auto produced 529,185 compressed bytes versus 482,152 with
`--enable-sozip no` (9.75% larger); payload bytes agree. Use `no` to avoid that tradeoff.
Writers retain at most 1,048,576 chunk offsets (8 MiB) per member; exceeding this budget
fails before adding an offset. Use a larger chunk size or disable indexing for larger members.

`list` intentionally checks every index offset: its index-table work is eight bytes per
additional chunk (plus a 32-byte header), so remote listings can fetch whole offset tables.
A local HTTP listing of the 48,788,679-byte USGS archive transferred 29,895 bytes
in two requests, including its 12,600-byte index (32 KiB chunks).
Random member opens check the header and requested chunks to keep window reads lazy;
a malformed requested chunk raises an error. `validate` performs the complete index,
independent-decoding and checksum checks. Decoder state and buffers are reused between
chunks; the offset cache mutex is released before archive I/O. TIFF prefetch hints are
not yet coalesced across ZIP chunks, so remote windows use on-demand range reads.
Native parallel member reopens reject changed archive identity, size or timestamps
without reparsing offsets against a different archive. When keeping paths, literal backslashes in Unix/remote names are preserved;
`--junk-paths` flattens either separator. Optimize preserves directory KV properties.

## translate

```sh
terrio translate INPUT OUTPUT [options]
```

`--srcwin`, `--projwin` (+ `--projwin-srs`), `-b` (repeatable), `--ot`, `--scale [SRC_MIN SRC_MAX
[DST_MIN DST_MAX]]`, `--exponent`, `--outsize W H` (pixels or `%`), `--tr`, `-r`, `--overview`
(`--ovr`), `--a-nodata`, `--a-srs`, `--a-ullr`, `--metadata` (`--mo`, repeatable), and the output
format options. Type conversion rounds and clamps as GDAL does.

The input's dataset metadata items (its default domain) are copied to outputs that can store them
(GeoTIFF's `GDAL_METADATA` tag, a PAM `.aux.xml` sidecar, and so on), as `gdal_translate` copies
them, whether the output is made whole or written by strips: terrio's own `TERRIO#` items and
subdataset names are left out. As GDAL 3.13.3 does, `TIFFTAG_MINSAMPLEVALUE` and
`TIFFTAG_MAXSAMPLEVALUE` are dropped when `--ot` (even to the input's type), `--scale` or
`--exponent` is given; `NITF_BLOCKA_*` items when `--srcwin`, `--projwin` or `--a-ullr` changes the
georeferencing (a resized output keeps them); `NODATA_VALUES` unless every band is kept in order;
and the WMS driver's `CACHE_PATH` unless the input is copied as it is (no option that changes the
values, the grid, the bands or the georeferencing, and `--overview AUTO` or `AUTO-0`). `--a-nodata`,
`--outsize`, `--tr`, `--a-srs` and `--overview` drop no other item. With an explicit `--overview`
level, `gdal_translate` takes the items from the overview's own dataset where the format has one
(a GeoTIFF overview lists little more than `AREA_OR_POINT`); `translate` copies the input's.
`gdal_translate` has no option to leave the items out (`-nomd` is `gdalwarp`'s), so neither has
`translate`. `--metadata KEY=VALUE` (`--mo`, repeatable, shared across GeoTIFF and COG raster
outputs) adds or replaces dataset metadata items over the raster's own, with the last value winning
for duplicate keys and `AREA_OR_POINT` setting the raster type. Band descriptions and band items are copied
as before; band `STATISTICS_*` items are dropped when the values or the grid change.

A window read at its own size is copied pixel for pixel only on whole-pixel offsets, or by
`nearest` from the pixel holding each output pixel's centre (a `--projwin` read by `nearest` starts
on a whole pixel). At a fractional offset it is resampled there by `-r`, its kernels and areas
reaching the pixels around it, whether the input is read whole (a format such as an Esri ASCII
grid) or by window.

Paletted `average` and `rms` resampling selects palette colors through the window reader.
It requires the original output type, no scaling or exponent, and full coverage of the output
grid. Partial coverage, including past-edge windows and some fractional `--tr` grids, returns
`Unsupported` instead of averaging raw indices. Integer-palette nodata must also have a finite,
in-range integer conversion in the source type. These limits apply to CLI/MCP and the Python/JavaScript path or byte translations
using this reader; Rust's direct in-memory `translate` retains its documented numeric-index
behavior.

An input without a geotransform of its own (an unreferenced GeoTIFF or JPEG 2000 file) gives an
output without one, unless `--a-ullr` assigns bounds: a GeoTIFF or COG without a tie point, a JPEG
2000 file without a GeoJP2 box, and a PNG, JPEG or WebP file without a world file. A CRS alone
(`--a-srs`) is still written, in a JPEG 2000 file's GeoJP2 box or beside a world file. `convert`
(unless `--t-srs` reprojects), pipelines and the commands whose output is on the grid of their
input (`fill-nodata`, `dem`, `calc`, `sieve`, `raster-clip`, ...) write such inputs the same way;
`warp`, `mosaic` and `retile`, which place their outputs on a grid, do write it. An unreferenced
PNG, JPEG or WebP write removes any existing `<stem>.wld` after the image is successfully written,
including a world file shared with a sibling image of the same stem. Failure to remove it reports
an error after the image write; an image write that fails leaves the world file alone.

A raster read by window (GeoTIFF/COG, Zarr, virtual rasters) is read for the output alone, as
`gdal_translate` reads it: the tiles of its window, of its bands, and, resized, from the overview
GDAL's `RasterIO` chooses for the output's size (`--overview AUTO`, the default), or from the level
`--overview AUTO-n`, `NONE` or a level number reads alone, as `gdal_translate -ovr` does. Without
`--outsize` or `--tr`, an explicit level number sets the output's resolution; `AUTO-n` keeps
the full-resolution output size, even when reading a coarser level. `AUTO-0` is equivalent
to `AUTO`. Rescaling (`--scale`,
`--exponent`) with resampling other than nearest neighbour reads the window from the whole raster
at full resolution (or the level read alone).
A window past the raster's edges, or past the edges of the level read alone, is translated at full
resolution (or from that level) from the part of it the window covers and the pixels around it
that the resampling kernels reach (a few, more when downsampling), with the same pixels as from the
whole raster. This applies to sources read by window (GeoTIFF, COG, PNG, JPEG, GeoPackage, HFA
and a VRT of such sources, each copied or read by nearest neighbour) and to Zarr stores; other
sources, including a VRT of warped, pansharpened or otherwise resampled sources, are still read
whole.

A COG output of a translation that changes nothing (no window, band selection, type, scaling, size,
nodata, CRS or bounds) copies the overviews of a GeoTIFF source with no mask, as
[`convert`](#convert) does and `gdal_translate -of COG` does with the source it is given as it is.

A GeoTIFF or COG output of such a raster is read, converted and written a strip of rows at a time,
as `gdal_translate` copies its output in chunks, so that neither the output nor the input is held
whole: a mosaic larger than memory can be translated. This covers outputs that copy a window of the
input (with `-b`, `--ot`, `--a-nodata`, `--a-srs` or `--a-ullr`) and those resized by nearest
neighbour, `bilinear`, `cubic` or `cubicspline` from the overview `--overview AUTO` chooses.
These are made whole before being written: outputs resized by `average`, `rms`, `mode` or `lanczos`
(a strip of them read alone differs from the whole output where it starts inside a source row),
resized from a level read alone (`--overview NONE` or a level number), of complex bands, or that
replace one of the input's files. A VRT is read by strips when its sources are GeoTIFFs or other
files read by window, copied or picked by nearest neighbour; other VRTs are read whole.
A strip holds about 64 MB of values (counted as 64-bit values; a sixteenth of a memory limit
below 1 GiB, a cgroup's or a resource limit), and a few strips are in flight. A
copy starting on a row of the source's tiles is read in strips of whole rows of tiles, so that each
tile is decoded once, when a row of tiles holds at most 2 GB of values: such a strip is larger than
64 MB on a wide tiled raster (1.2 GB for a 98304-pixel-wide RGB mosaic of 512-row tiles). Other
copies, and sources with taller rows of tiles, decode again the tiles a strip edge splits.

## warp

```sh
terrio warp INPUT... OUTPUT [options]
```

`--t-srs`, `--s-srs`, `--tr`, `--te` (+ `--te-srs`), `--ts`, `--tap`, `-r` (`near`, `bilinear`,
`cubic`, `cubicspline`, `lanczos`, `average`, `rms`, `mode`, `min`, `max`, `med`, `q1`, `q3`,
`sum`), `--srcnodata`, `--dstnodata`, `--srcalpha`, `--nosrcalpha`, `--dstalpha`, `--ot`,
`--cutline` (+ `--crop-to-cutline`), `--et`,
`--order`, `--tps`, `--rpc`, `--to` and `--wo`. Several inputs are mosaicked into one output.
Tagged source alpha bands are detected automatically (matching `gdalwarp`); `--srcalpha` forces the
last source band as alpha, `--nosrcalpha` disables automatic source-alpha detection, and
`--dstalpha` appends an output alpha band identifying unset or transparent pixels. The default output grid
follows GDAL's `GDALSuggestedWarpOutput2`, whose size `-r sum` rounds up as `gdalwarp` does, so
that the output covers the whole source (also with `--ts` or `--tr` alone, without `--te`); `--dst-transform X0 A B Y0 D E` with `--ts` sets any
affine output grid instead, rotated ones included (GDAL's warper API, which `gdalwarp` does not
expose). Rotated and south-up inputs are warped through their
geotransform; a GeoTIFF georeferenced by GCPs is warped with GDAL's GCP transformers: a
homography from 4 or 5 GCPs, otherwise a polynomial (of order 2 from 6 GCPs, else 1, or
`--order 1|2|3`), or thin plate splines (`--tps`), giving `gdalwarp`'s pixels.

Images with RPCs (the GeoTIFF RPC tag, or a `_RPC.TXT` or `.RPB` sidecar) are warped with GDAL's
RPC transformer when they have neither a geotransform nor GCPs, or with `--rpc` (`gdalwarp
-rpc`). `--to KEY=VALUE` passes its options as `gdalwarp -to` does: `RPC_HEIGHT`,
`RPC_HEIGHT_SCALE`, `RPC_DEM` (a DEM giving the ground height, read whole), `RPC_DEMINTERPOLATION`
(`near`, `bilinear`, `cubic`), `RPC_DEM_MISSING_VALUE`, `RPC_DEM_SRS`,
`RPC_DEM_APPLY_VDATUM_SHIFT`, `RPC_PIXEL_ERROR_THRESHOLD` and `RPC_MAX_ITERATIONS`. `METHOD=GEOTRANSFORM`
requires each input's own geotransform. If an input also carries geolocation arrays, warp it
separately to select its geotransform. `GCP_POLYNOMIAL`, `GCP_TPS`, `GCP_HOMOGRAPHY` and
`RPC` select the first input's georeferencing. `GEOLOC_ARRAY` requires geolocation arrays
on every input. An option that `warp` does not read is refused, such as `COORDINATE_OPERATION`
(`gdalwarp -ct`), which terrio has no equivalent of. The `RPC_*` options
change nothing for an input without RPCs. As `gdalwarp` for a source with RPCs, 5 more source pixels
are read around each chunk, an RPC DEM makes the transformations exact (`--et 0`) and samples every
edge point, and a GeoTIFF output is warped only where the source's footprint falls. `--wo SOURCE_EXTRA=n`, `--wo SAMPLE_STEPS=ALL` and
`--wo SKIP_NOSOURCE=NO` set those warp options, and `--wo CUTLINE_ALL_TOUCHED=YES` keeps
every pixel a `--cutline` touches (other warp options are ignored, with a warning).
With `--crop-to-cutline` too, the output of a source neither reprojected nor rotated grows to the
source's pixel edges. With `--tr` it still starts from them, where `gdalwarp` starts from multiples of the
resolution and can miss touched pixels; `--tap` takes those multiples. So do the other sources with
`--tr`.
On ICEYE images with a Copernicus DEM, the output grids and pixels follow `gdalwarp`.

The first input's dataset metadata items are copied to the output and, when it has as many bands as
the output, its band items, descriptions and units. As in `gdalwarp` (GDAL 3.13.3), an item that a
later input holds with another value, or that only a later input has, becomes `*`, except
`AREA_OR_POINT`, which becomes `Area`; a description or unit that a later input does not share is
dropped; letter case is ignored in both comparisons; and band `STATISTICS_*` items are never copied.
`--nomd` copies none of these, as `gdalwarp -nomd`, and a `Point` raster becomes `Area`; Python and
R take `copy_metadata`, JavaScript `copyMetadata`. `mosaic` and `tile` do not copy the items.

A single input's band scales and offsets are copied too, also with `--nomd`, as `gdalwarp` does (GDAL
3.13.4). `mosaic` keeps those that all its inputs share, and warns where they differ.

Unlike `gdalwarp`, these are left out too:

- dataset `STATISTICS_*` items, and the `TIFFTAG_*` items of a GeoTIFF;
- the items PCRaster, GRIB and netCDF files are written by: `PCRASTER_*`, `GRIB_DISCIPLINE`,
  `GRIB_IDS`, `GRIB_PDS_PDTN`, `GRIB_PDS_TEMPLATE_NUMBERS`, `GRIB_UNIT` and `NC_GLOBAL#*`;
- the `.prj` text of a text grid (such as `surfer_prj_text`), and the items of netCDF and GRIB
  bands that `terrio info` lists among the dataset's (such as `BAND_1#units`);
- a `CACHE_PATH`, or with `--dstalpha` a `NODATA_VALUES`, of a later input, which `gdalwarp` turns
  into `*`.

`--overview` (`--ovr`) selects `AUTO` (the default),
`AUTO-n` (n levels finer), `NONE` (full resolution), or a stored level numbered from 0.
The target grid is always planned from full-resolution metadata before choosing source
overviews. Downsampling remote COGs therefore fetches coarse tiles instead of full-resolution
pixels. An unavailable explicit level falls back to the last available level, as GDAL does.

```sh
terrio warp scene.tif scene_4326.tif --rpc --to RPC_HEIGHT=120
terrio warp scene.tif scene_utm.tif --rpc --to RPC_DEM=dem.tif --t-srs EPSG:32720 -r bilinear
```

With `-r sum`, each output pixel adds the valid source pixels it overlaps, each weighted by the
share of its area inside the output pixel. The corners that outline those shares are transformed
exactly, whatever `--et` is. Source windows include these exact corners as well as the
sampled bounds: a 256 × 256
tile reprojected from UTM to Web Mercator at the source's resolution totals the integral of the
source over it within a relative error of 10⁻⁹. Transforming every corner and bounding its footprint takes additional work;
see [validation and measured costs](testing.md#exact-sum-footprints). A footprint across the
antimeridian adds the source on both sides of it, as the area methods below take it.

With `-r average`, `rms`, `mode`, `min`, `max`, `med`, `q1` or `q3`, each output pixel takes the
valid source pixels inside its footprint on the source grid: where the footprint runs past the
source's edges, only its part inside the source counts, and `average`, `rms` and `mode` weigh each
source pixel by its area inside that part. A footprint counts within the source window that its
chunk of the output reads, and an output pixel is left empty only when no valid source pixel of
that window lies inside it or a required footprint corner cannot be transformed.
An unrotated geographic source warped into another CRS uses a polygonal footprint
through all four exactly transformed corners. A corner on a projected point pole
has separate longitude limits along its two incident edges, so the pole's arbitrary
inverse longitude cannot select another sector. Source-cell overlap areas provide
the weights, and both grid policies plan reads from the same polygons. Other source
grids retain their diagonal-corner rectangular footprints. These polygonal
approximations can differ from GDAL's diagonal rectangles, especially near poles.
For floating-point `mode`, a newly encountered value can become the leader when
its overlap exceeds the current leader's accumulated overlap. Equal weights keep
the first value in source traversal order. This rule also applies to nonpolar warps.
It intentionally differs from GDAL 3.12.1's floating-mode insertion rule: for
three distinct values with overlaps 0.1, 1.0 and 0.1, Terrio selects the middle
value while GDAL selects the first.
On a geographic source with an unrotated grid, warped into another
CRS, a footprint across the antimeridian takes the source on both sides of it, as one across any
other meridian does: near both edges of a source of every longitude, and its part on the source's
side of one that ends at the antimeridian. A footprint counts as across it when its corners lie
more than half a turn of longitude apart on the source grid and the source position of its centre
lies outside them. Any other footprint keeps its corners: a coarse pixel's, whose centre lies
between them, and that of a pixel more than half a turn wide, whose corners lie less than half a
turn apart, which takes the source between them.

For an unrotated geographic source covering exactly one longitude turn, the stored grid's
edges are periodic wherever its origin lies. Sources stored from 0° to 360° and from 180° W to
180° E therefore sample the same geographic field, including warps within the source CRS.
Point samples and interpolation neighbors wrap by the source's longitude period. Area methods
and `sum` include both stored edges when a footprint crosses that cut, including a cut at 0°.
This does not wrap latitude or extend a regional source beyond its right edge.
Interpolation halos are periodic too. A coarse bilinear filter accumulates the weights of
every periodic image inside its support; it does not clip the filter at the stored cut.
This source-extension rule applies under both grid policies and can differ from GDAL's
finite-edge clipping for coarse global filters.

That is right for a field that is continuous across the stored edge. For one that is not, such
as longitudes, class codes or a product made per hemisphere or per tile, pass
`--periodic-longitude false`: interpolation neighbors then stay inside the stored columns, as
for a regional source, and the edge columns are not blended. A point a whole turn away is still
found on the source, so nearest-neighbour results do not change, and area methods and `sum`
still count both stored edges under a footprint that crosses the cut: they measure what the
footprint covers, and `sum` would otherwise lose it.
Python's `warp`, `terrio.rio`'s `reproject` and `WarpedVRT` accept
`periodic_longitude=False`; JavaScript's `warp` accepts `periodicLongitude: false`. A
serialized warped VRT cannot record it: write a materialized output.

Regional geographic sources also accept a longitude a whole turn away when it falls inside
their stored columns. A source from 160° E to 200° E therefore covers 180° to 160° W.
The shift uses the CRS's angular period, rather than the regional raster's width. A source
ending at 180° E keeps its excluded right edge; a source starting at 180° W owns that meridian.
A nearly full world keeps its actual uncovered gap, including when cell sizes are rounded.
These rules apply to point samples and area footprints under both grid policies. They do not
make regional interpolation halos periodic or change placement of sources wider than a turn.

The geographic area kernels described above bound all their polygonal footprints
before reading source data. For other kernels, the window holds the footprints
of its chunk unless a strongly curved
transformation takes one past the points the window is sampled from: such a footprint is shortened,
and its pixel can then differ with the chunks the warp splits the output grid into.
With chunk-dependent sampling, the sampled source window can also omit one side of an
antimeridian-crossing footprint; default stable sampling avoids that window-selection gap.
With chunk-dependent sampling, the source window of a kernel other than `sum` also reaches a pole
of the source's CRS that lies inside or beside its chunk, which the points sampled along the
chunk's edges do not bound.
For a source wider than one longitude turn, repeated longitudes are read at the single placement
with the greatest overlap. If no single placement covers the footprint, the part beyond the
other edge is omitted. Covering that remainder without counting repeated longitudes twice is
tracked in [#884](https://github.com/opengeos/terrio/issues/884).

### Warp source overviews

```sh
terrio warp large-cog.tif preview.tif --ts 256 256 --overview AUTO
terrio warp large-cog.tif finer.tif --ts 256 256 --overview AUTO-1
terrio warp large-cog.tif full.tif --ts 256 256 --overview NONE
terrio warp large-cog.tif level.tif --overview 1
```

Overview selection changes which stored pixels are resampled; the final grid remains
based on the full-resolution source. Use `NONE` when the source pyramids were built
with a filter unsuitable for the analysis. Mosaics select a level independently for
each source. GCP/RPC transformations retain their full-resolution coordinate meaning.

With `-r sum`, an overview has one pixel per block of the source's pixels, which counts for
the source pixels it stands for, `(W / w) × (H / h)` for a `w × h` overview of a `W × H`
source (exact ratios), so that the sum estimates the source's total at the overview's cost:
`AUTO`, `AUTO-n` and `--overview n` read an overview so, and `--overview NONE` sums the full
resolution exactly. The estimate is the exact total, up to floating-point rounding, where the
overview holds the means of the pixels it covers (an `average` overview of a floating-point
source without nodata), when the requested footprint covers complete overview cells. A crop
through overview cells makes even the total approximate: a 2 × 2 block [100, 0; 0, 0] has mean
25, so a crop containing only the 100-valued source pixel estimates 25 instead of 100 from that
overview. It is also approximate where those means were rounded to an integer type,
where a block is partly nodata (its mean counts for the whole block, so the estimate exceeds
the sum of the valid pixels there; a block wholly nodata stays nodata), and where the overview
was resampled otherwise than by average (a `nearest` overview gives an estimate from a sample of
the pixels). Per output pixel, it is approximate where an output pixel cuts overview pixels,
whose values it shares by area. Over 256 × 256 outputs of a 16384 × 16384 raster with average
overviews, at 16, 32 and 64 times its pixel size, the totals were within 2 × 10⁻⁷ of the source's
for Float32 and Float64 data, 0.4% to 0.6% above them for UInt16 data, whose averages are
rounded at each level, and 1.4% to 2.6% above them for Float32 data 7% nodata, in two corners
and in holes 40 pixels wide. These measurements are not an error bound: nodata holes smaller
than an overview cell can disappear into its valid-pixel mean. For example, a block with one
valid value 100 and three nodata pixels has mean 100; counting it over the whole block
estimates 400 instead of the valid total 100. An internal mask has the same limitation when
its overview records only valid/invalid, without the fraction of valid source pixels.

For nonnegative data and complete overview cells holding exact area-weighted valid-pixel
means (without integer rounding), the excess is each partly valid cell's mean times the
area of its invalid portions in source-pixel units, summed over those cells. With a constant positive valid value
and invalid fraction `p` entirely in partly valid cells, the estimate is `1 / (1 - p)`
times the valid total: 7.9% nodata can give about 8.6% excess relative to that total.
Variable values, integer rounding and cropped cells prevent treating the nodata fraction
alone as a general bound. A separate 4096 × 4096 Float32 example in
[#707](https://github.com/opengeos/terrio/issues/707), with 7.9% nodata in corners and
40-pixel holes, overcounts by 7.1% at ×64, but only 0.03% at ×8, where the holes align
with complete overview cells. Overview sums can also mark output pixels valid where
full-resolution sums have no valid source contribution. Choose a finer stored level with
`--overview n` (zero is the first and finest overview), or `AUTO-n`, which can reduce this effect.
The improvement is not monotonic for variable values and independently built overviews.
Use `--overview NONE` when valid totals and full-resolution nodata coverage are
required.

A sum outgrows small integer types: a `UInt16` output stores 65535
for any larger sum, so give a coarse `sum` `--ot Float32` or `--ot Float64`.

A `sum` of one source without a cutline holds the source window of an output chunk, which the
warp's working memory (64 MiB) bounds: a coarse output, such as `--ts 1 1`, is a chunk too small
to split, whose window, often the whole source, is read and summed a strip of rows at a time,
with the same output. A strip holds as many rows as the working memory does, at least one, and
the next strip is read while one is summed, so two are held at once. A `sum` with several
sources holds one of them (or its overview read) at a time: the window that the output takes from
it. Either way, the shares of each output pixel's footprint are computed a few rows at a time. When the source pixels a `sum`
would hold at once (4 bytes per pixel for one Float32 band) exceed 4 GiB, the `sum` is refused
before its source is read; set `TERRIO_WARP_SUM_MAX_BYTES` to a positive integer byte count to
change the budget, or sum a level with `--overview n`. Invalid settings are argument errors.

Forced GCP overviews can give slightly different automatically suggested bounds than GDAL,
which refits GCPs at the selected resolution. Specify `--te` and `--ts` for an identical
target grid; Terrio keeps its full-resolution grid while selecting source pixels.

Swaths from netCDF and HDF-EOS use their longitude/latitude geolocation arrays automatically
when no GCP/RPC method is supplied. `--geoloc` (or `--to METHOD=GEOLOC_ARRAY`) requires arrays
on every source. Pixel/line offsets, separate sampling steps and RFC 4's `PIXEL_CENTER` or
`TOP_LEFT_CORNER` conventions are honored. The center shift is half a **geolocation-array
step**, including subsampled arrays. Coordinates interpolate bilinearly; an indexed inverse
maps output pixels through the same resampling kernels as other warps.

```sh
terrio warp 'NETCDF:"swath.nc":/PRODUCT/qa_value' swath.tif --geoloc --t-srs EPSG:4326 --tr 0.05 0.05
```

Coordinate nodata, NaNs, infinities and invalid geographic latitudes invalidate the neighboring
cells; no interpolation bridges those holes. Adjacent geographic longitudes are unwrapped
across the antimeridian; use canonical longitude extents on either side for GDAL comparisons.
Arrays must have matching dimensions of at least 2 by 2 and positive steps. Cutlines with
geolocation arrays are currently unsupported. Automatic selection preserves an existing affine
cutline workflow when the dataset also has a usable affine transform; explicitly selecting
geolocation arrays still rejects cutlines. Coordinate arrays and their cell index are held
in memory. The index stores only cell envelopes and array positions; its size is linear
in the number of valid cells, in addition to the two coordinate arrays. The inverse solves bilinear cells directly; GDAL's inverse backmap can differ by a
few boundary pixels, particularly with sparse arrays or invalid nodes. The conformance suite
reports those mask differences explicitly. Specify `--te` and `--ts` to compare identical grids.

### Coordinate operation safeguards and warp kernel versions

`crs` and `convert` accept repeated `--ct-opt KEY=VALUE`; `warp` accepts the same
coordinate operation controls through its existing `--to KEY=VALUE` option:

```sh
terrio crs EPSG:4610 --to EPSG:4326 110 35 --ct-opt ALLOW_BALLPARK=NO
terrio convert input.shp output.geojson --t-srs EPSG:4326 --ct-opt ONLY_BEST=YES
terrio warp input.tif output.tif --t-srs EPSG:2056 --to ONLY_BEST=YES
```

`ALLOW_BALLPARK=NO` excludes approximate datum operations; a CRS pair with no
remaining operation fails. `ONLY_BEST=YES` requires the best registered operation
for each point assuming all datum grids were available; it fails if that operation
needs a missing grid. Ordinary out-of-domain coordinates remain invalid pixels in a warp. `ONLY_BEST` alone still permits
a ballpark when no better operation exists. Defaults preserve fallback behavior.
Warnings report ballparks between different ellipsoids, missing best-operation
grids (sampled at the first coordinate with default options, with
`TERRIO_NETWORK=ON` / `TERRIO_GRID_DIR` guidance), and operations used
outside their area of use. Parallel work aggregates warnings, which appear once
on stderr and in MCP tool result text. Heights follow GDAL too: between CRSs with
heights, keeping a vertical CRS's heights as they are (PROJ's ballpark vertical
transformation) fails with `ALLOW_BALLPARK=NO`, and with `ONLY_BEST=YES` when a
geoid model or vertical transformation exists but does not apply (its grid is
missing, or the point is outside it). With default options, heights not converted
because a geoid model covering the point did not apply (its grid is missing, could not
be read or downloaded, or has no value at the point) are reported by a warning, as a
missing horizontal grid is.
`PROMOTE_TO_3D=YES` takes the heights of 2D CRSs as ellipsoidal heights, so that
datum transformations change them, as GDAL does after `PromoteTo3D` on both CRSs
(`terrio crs EPSG:28992 --to EPSG:4979 --dim 3 85000 447000 0 --ct-opt PROMOTE_TO_3D=YES`).
Point-cloud reprojection currently rejects `--ct-opt` because it does not support
these controls.

Warp sampling defaults to a grid-invariant policy: aligned tiles, VRT windows and
memory chunks use the same coordinate approximation spans and local kernel footprints.
This applies to all resamplers, including with the default approximation threshold.
It changes values where GDAL's chunk-dependent approximation or kernel scales would
change them. It does not promise pixel-identical results with GDAL's default warper.
The shared warper also uses this default for reprojection inside tiles, retile,
mosaic, catalogs and update operations. Those paths use `TERRIO_WARP_GRID=GDAL`
to select the historical sampling policy.

A mosaic warps each source where it lies in the output, found from a sparse lattice of output
points. For sources whose datum transformation can use grids or change by location, the pixels
where the lattice finds nothing are checked one by one, once for all the sources of the same CRS
and pixel size, so that a local change is not missed. Sources in memory are warped over the full
output instead when the check would cost more than it spares. Sources read by window are always
checked, and read what the output needs. Area-based reads can round slightly differently when a
window changes where accumulation starts.

Stable sampling spends additional CPU on local source-support planning. It recomputes
bounded row scratch rather than retaining a scale matrix for a whole working chunk.
For a 3612×3612 USGS DEM reprojected to 3121×4044 Float64 Web Mercator pixels,
reading all 208 windows of up to 256×256 pixels through `WarpedVRT` took median
process CPU times of 4.61 s stable versus 1.60 s reproduction for bilinear, and
4.17/1.74 s for cubic. These are single-thread optimized local measurements at
approximation threshold 0.125, after one warmup and over three measured runs;
other grids, kernels and storage can have different costs.

GDAL 3.13 changed warp kernel scales and the bilinear/cubic downsampling threshold.
`warp --kernel-version 3.12` selects the earlier arithmetic; without the option, warp follows
`TERRIO_GDAL_COMPAT` (`3.12` or `3.13`), else `3.13`. To reproduce the corresponding
GDAL chunk-dependent sampling, also pass `--grid-invariant false`, or set
`TERRIO_WARP_GRID=GDAL`. An explicit `--grid-invariant true` overrides that setting.
Terrio's chunk-dependent source windows of kernels other than `sum` also reach a pole of the
source's CRS inside or beside their chunk, which the points sampled along the chunk's edges do not
bound, so that a grid holding a pole is written up to it. Values in such a chunk can therefore
differ from those of a window bounded by those points alone.
With the 3.12 kernel scales, a chunk whose sampled points cross the 180° meridian, of a periodic
source covering one longitude turn or of a regional source narrower than a turn, takes its scale
from the arc of longitudes those points span across the meridian, when it is shorter than half a
turn, rather than from their least and greatest longitudes, which lie the long way round: chunks
mirrored across the meridian get mirrored kernels. A regional source places that arc in its
stored columns, a whole turn away where needed, as it places the longitudes of a chunk that does
not cross the meridian; an arc reaching both of its stored edges keeps the scale of the stored
columns between them. With `--periodic-longitude false`, the stored edges of a source covering
one turn are a regional source's, and such a chunk keeps the scale of the stored columns between
those longitudes.
Both kernel-version selectors apply Terrio's periodic global-source boundaries and the
pole-window extension described above; these policies can differ from GDAL's finite-edge
or edge-only window planning even with chunk-dependent sampling selected.
Both policies retain lazy window/overview reads. Python's `warp` and `WarpedVRT`
accept `grid_invariant=True|False`; JavaScript's `warp` accepts `gridInvariant`.

A serialized warped VRT uses the reader's configured kernel version and grid policy.
VRT creation rejects per-call policies that differ from the current configuration.
Materialize output to preserve those choices across readers with different settings.
The native `TERRIO_WARP_GRID` selector accepts `GDAL` or `STABLE`, ignoring case;
an unknown value records a warning and selects stable sampling.

By default terrio also reproduces the other GDAL 3.13 behaviors where releases differ;
`TERRIO_GDAL_COMPAT=3.12` selects GDAL 3.12's:

- warp working types start from the source's type (an Int8 source stays Int8);
- resampled reads and overviews give NaN pixels of masked floating-point chunks no weight;
- netCDF rows follow the `GDAL` global attribute when a `GeoTransform` agrees with the
  coordinates;
- the WebP driver's refusal of non-Byte data uses GDAL 3.13's wording;
- the Python rasterio and pyogrio compatibility layers report `LAYOUT=COG` for COG-shaped
  TIFFs opened read-only and write GeoJSON features without spaces.

Terrain arithmetic (`dem --kernel-version`) stays explicit: its 3.13 profile covers slope
and standard hillshade only.

Every netCDF file terrio writes, whatever `TERRIO_GDAL_COMPAT` is, carries a `GDAL` global
attribute (`GDAL 3.12 conventions, written by terrio`) declaring GDAL's row order (south to
north under a north-up `GeoTransform`): GDAL 3.13 reads the rows of a file without it upside
down, and GDAL 3.12 reads the file as before.

GeoTIFF and COG translation and warping preserve `AREA_OR_POINT=Point`, including
point tie points and rotated affine transforms, without moving pixel corners.

Writing a PixelIsPoint GeoTIFF requires a CRS. A write with an unknown CRS is
rejected before creating the file, avoiding a half-pixel origin shift without
a corresponding raster-type GeoKey.

Remote listings limit each HTML index to 4 MiB and each object-store XML page to 16 MiB; larger pages fail explicitly.

Recursive copy destinations must remain within their destination tree, including ordinary
local copies: directory symlinks that escape it are refused. Same-device directory moves
rename the directory without copying payloads and report zero copied files/bytes.
Plain HTTP source discovery currently probes the directory-index URL before the file
range request; a file can therefore cost an extra GET, usually a 404.


Raster comparison reads TIFFTAG items, embedded RPC tags and PAM sidecar metadata
from local filesystem inputs. HTTP and archive comparisons use the reader's
metadata and do not add those local-file extras. Comparing a local file to its
remote/archive copy can therefore report metadata differences; use the applicable
metadata/RPC skip options for a pixel-focused comparison across those locations.

## mosaic

```sh
terrio mosaic INPUT... OUTPUT [options]
terrio mosaic @filelist.txt OUTPUT [options]    # inputs listed in a file, one per line
```

`--resolution highest|lowest|average|user`, `--tr`, `--te`, `--tap`, `--separate`, `-b`,
`--nodata`, `--srcnodata`, `--dstnodata`, `-r`, `--t-srs`. A `.vrt` output writes a GDAL VRT that
references the inputs; other outputs hold the mosaicked pixels. Each input is its whole raster
(`SrcRect`), placed where it falls on the mosaic's grid (`DstRect`), past the mosaic's edges where
the input extends past them, so that a resampling kernel at the edges of a `--te` extent still reads
the input's pixels beyond it.

Local inputs are read in place, not copied. A COG written a strip at a time keeps its compressed tiles in unnamed
temporary files next to the output until it is laid out, as GDAL's COG driver does, so these tile
spools need no space on the system drive. The output's drive needs room for them, about the size
of the COG, as well as the COG while it is written, and a slow or network drive writes them at its
speed. `TERRIO_TMPDIR` (or `CPL_TMPDIR`) names another directory for them. An output through a
symbolic link, or a `/dev/stdout` redirected to a file, spools beside the file it names; a pipe or
device spools in the system's temporary directory. Zip members extracted to be read, remote inputs
downloaded whole and copies to an object store spooled to a file use the `TERRIO_TMPDIR` (or
`CPL_TMPDIR`) directory too, else the system's; a directory named there that does not exist fails
them, naming it. Point cloud writers, the OSM reader, SOZip writes and the spill files of vector
conversions use it as well.
The spool directory must be writable even when replacing an existing writable output file;
choose an override directory when the output directory does not permit creating files.

## Serialized virtual rasters

```sh
terrio warp dem.tif projected.vrt --t-srs EPSG:3857 --ts 512 512
terrio convert projected.vrt crop.tif --srcwin 32 48 128 128
```

A `.vrt` warp destination (or `--format VRT`) writes a GDAL-compatible virtual
warp without reading the source pixels. Source references are absolute, so the
file can be written in a different directory. GDAL can read the result. Reading a
VRT resolves relative sources against its original location, including URLs and
archive members, and reads only windows needed for the requested output.

Serialized affine/reprojection, polynomial GCP, TPS, homography and RPC
transformers are supported. Warped reads use the declared VRT block boundaries,
preserving GDAL's approximation and resampling behavior for cropped requests.
Band mappings may reorder or repeat source bands; nodata is retained per band,
including `UNIFIED_SRC_NODATA=YES`, `NO` and `PARTIAL`. GeoTIFF file output uses
a `.aux.xml` sidecar when nodata differs between bands or a Float32 nodata
value needs its original double precision; keep that sidecar with the TIFF. A standalone TIFF byte buffer has only the shared embedded nodata tag.
Raster creation options (compression, tiles, masks, overviews and metadata overrides)
are rejected for a serialized warp; set the warp grid through the warp options.
With `sum`, each output pixel is the sum of the valid source pixels it overlaps,
each weighted by the share of its area inside the output pixel, so that a grid
covering the source keeps its total, up to floating-point rounding, in a
floating-point output; an integer output also rounds each pixel to a whole number
and clamps it to its type's range (a Byte output stores 255 for a sum of 400).
A `sum` whose source dataset is opened at an overview level (`OVERVIEW_LEVEL`, which
`terrio warp` writes for the overview it reads) counts each of its pixels for the source
pixels it stands for, as `terrio warp -r sum` counts the overview it reads.
Its memory budget is that of `terrio warp -r sum` (`TERRIO_WARP_SUM_MAX_BYTES`), and a
window converted to another working type counts what the conversion holds at once: the
window in its source type, as f64 values and, unless that type is Float64, in the working type.
GDAL 3.12's generic `sum` polygon path can lose overlap area on pixel boundaries,
including when a redundant identity CRS transformer disables its affine fast path.
Terrio preserves conservative affine overlap sums; its results match GDAL's affine
path within one Float32 ULP, and can differ from that generic clipping behavior.
Serialized cutlines, alpha warps and geolocation transformers are currently
reported as unsupported; use a materialized warp for those supported by the
normal warper. Custom `INIT_DEST` values are also unsupported.

`VRTDerivedRasterBand` supports the scalar built-ins `sum`, `diff`, `mul`, `div`,
`mean`, `min`, `max`, `sqrt`, `real`, `imag`, `conj`, `mod`, `inv`, `intensity`,
`log10`, `dB`, `dB2amp`, `dB2pow`, `pow` and `exp`, with numeric arguments,
source transfer types and applicable nodata behavior. Complex-valued derived
buffers, external pixel functions and expression languages are unsupported.

A 1×1 unnormalized VRT kernel is applied once, matching GDAL 3.13.3
(coefficient 2 maps sample 3 to 6).

`KernelFilteredSource` supports odd full/separable kernels, normalization and
`min`, `max`, `stddev`, `median` and `mode`. Kernels read the necessary halo and
replicate source edges as GDAL does. The 3–99 limit applies to `--size`; explicit matrices
can be larger odd squares, matching GDAL. Their work per pixel grows with the
number of coefficients. Explicit dataset masks, `SourceBand mask,N`
and `ComplexSource` with `UseMaskBand` are read lazily.

When a read changes the buffer size with Average, RMS, Mode, or an interpolating
kernel, ordinary `SimpleSource` and `ComplexSource` bands can delegate the
request to the contributing source bands. Their nodata or mask then supplies
the sample weights, even if the VRT band declares no nodata. The VRT band
keeps its declared metadata. A direct source read with no valid samples
uses the source kernel's fill. `ComplexSource` can leave that output pixel to
an earlier source or the VRT background through `<NODATA>` or `<UseMaskBand>`.
When both dimensions are reduced across source boundaries and no contributing
source has an overview available, GDAL composites at VRT resolution first.
On that path, `ComplexSource` controls which source pixels are drawn and the
VRT band's own nodata or mask controls resampling of the composite.

A source reads only the pixels that meet its `SrcRect` and writes only inside its `DstRect`,
whatever their offsets. Its window is copied one for one only at the same scale and on whole-pixel
offsets; otherwise it is resampled by the source's method, `nearest` taking the pixel nearest each
output pixel's centre (`terrio mosaic` writes fractional offsets when its grid is a fraction of a
pixel off a source's). A method sampling a point (`nearest`, `bilinear`, `cubic`, `cubicspline`,
`lanczos`) writes an output pixel only if its centre is inside the `DstRect`, its kernel weighted
over the pixels that meet the `SrcRect`, as at the source's edge. An area method (`average`, `rms`,
`mode`, `min`, `max`, `med`, `q1`, `q3`, `sum`) gives an output pixel partly inside the `DstRect`
the part of the source inside it, so a `sum` source adds its `SrcRect`'s total, a pixel cut by its
edges counted for its part inside. A `KernelFilteredSource` filters its band before the window is
taken: its kernel reads the pixels around the `SrcRect`.

A VRT has the overviews of its first source (the first source of the first band that has one), at
the VRT's own scale, so a reduced read of it (`terrio translate --outsize`, `terrio warp` with
`--overview AUTO`, `read_resampled` and `out_shape` in Python) reads its sources' overviews rather
than their full resolution. An overview of the VRT reads each source from the source's own
overview of the same scale, with its `SrcRect` and `DstRect` scaled to it. A source without one is
read from its nearest finer level, full resolution at worst, and its method resamples that to the
VRT's level, so it costs a finer read; a mosaic whose sources share their overviews reads each
from its own. The first source alone is opened to list the overviews, for its header; a read opens
the sources in its window. A VRT with a `KernelFilteredSource`, whose kernel spans full-resolution
pixels, has none, nor have warped and pansharpened VRTs. The listing is fixed for the lifetime
of the open VRT, including an empty listing if its first source cannot be opened. After a
transient source failure, reopen the VRT to discover its overviews.

Mixed native band types use a common numeric buffer selected with GDAL-style
`DataTypeUnion` promotion, preserving Float64 precision. Plain and derived bands
round to their declared type before entering that buffer. A selected lazy band
retains its native type. Warped VRTs convert source windows and compute shared
blocks in the XML `WorkingDataType`; if omitted, it is inferred from source,
destination and nodata types. The working block converts directly to the requested
common buffer, as GDAL's warped dataset RasterIO does. This can retain fractional
working values for an integer-declared band in a multiband read; reading that band
alone converts to its native integer type. Python GDAL's default `ReadAsArray`
chooses Float32 for any mixed dataset; use its explicit `buf_type` argument to
compare a promoted Float64 buffer.

VRT files opened by path use the caller’s normal file and network access.
Python `open_vrt(xml, sources)`, JavaScript `openVrt`, and Rust `into_lazy`
require every source reference, including masks and RPC DEMs, in the supplied map.
Missing entries are refused before source reads. Map keys match stored references
exactly; Python map values may explicitly authorize paths or supply bytes.
A supplied VRT document is resolved against the same map (Rust
`VirtualRaster::open_supplied`); supplied STAC, STACTA and STACIT documents are
refused, because they name further datasets.
For heterogeneous plain/derived bands, a shared buffer uses the common numeric
type needed by its requested bands. Each band's declared rounding is retained;
a leading Byte band does not truncate later floating-point bands.

The Rust `VirtualRaster` API parses and serializes these descriptions. Its
`into_lazy` source map supports filesystem-free reads in WebAssembly. Rust callers
that deliberately trust an XML description can opt into `into_lazy_with_files`
to resolve missing map entries against the filesystem or network.

Warped VRT block evaluation is limited to 8,388,608 samples across all bands per
declared block. Larger blocks return an unsupported error, including for small
subwindow reads, to keep temporary memory bounded while preserving GDAL block semantics.

## Raster management

The vector commands `create`, `edit` and `update` retain their existing names.
Use `create-raster`, `edit-raster` and `update-raster` for raster management:

```sh
terrio create-raster filled.tif --size 256,256 --ot Float32 --burn 7 --crs EPSG:3857 --bbox 0,0,256,256
terrio create-raster template.tif --like dem.tif --copy-metadata --copy-overviews
terrio edit-raster filled.tif --nodata -9999 --metadata 'SOURCE=A & B' --stats
terrio edit-raster filled.tif --t-srs EPSG:4326 --error-threshold 0.1
terrio overviews filled.tif 2 4 --resampling average
terrio overviews filled.tif --refresh --bbox 0,0,128,128
terrio update-raster replacement.tif filled.tif --resampling bilinear
terrio overviews filled.tif --clean
```

`edit-raster` also sets the georeferencing with `--crs`, `--bbox`, `--geotransform` (six
comma-separated values, GDAL's `-a_gt`) or a repeatable `--gcp pixel,line,x,y[,z]`, and removes
values with `--unset-nodata`, `--unset-metadata KEY` (repeatable), `--unset-all-metadata`
(`-unsetmd`) and `--unset-stats`. `--approx-stats` stores statistics computed from an overview or
sampled blocks rather than every pixel, and `--hist` stores histograms.

Overview methods are nearest, average, min, max and mode. Without factors or `--levels`, automatic
levels stop at the first overview that fits in `--min-size` pixels (256). Existing unrequested
levels are retained, except that `--external` levels added band by band (uncompressed or several
bands, without an alpha band) recompute the `.ovr`'s other levels with the new method, keeping their `RESAMPLING` item,
as GDAL does. `--external` manages the supplied filename's `.ovr` sidecar,
including when that filename is a symlink, and reads that `.ovr` under
`TERRIO_DISABLE_READDIR_ON_OPEN=EMPTY_DIR` too, where other opens do not (the `.msk`, `.aux.xml`
and `.ovr.msk` beside the raster still follow the option). `--external --refresh` over an extent
(`--bbox` or `--like`) keeps the `.ovr`'s pixels outside it for any local format external
overviews are built for (VRT, PNG, JPEG, JPEG 2000, Imagine, ENVI, ...), reading that `.ovr` in
place of a VRT's or JPEG 2000 file's own levels; it is refused for a raster with overviews of
its own (a GeoTIFF's internal ones, an Imagine file's; under `EMPTY_DIR` an Imagine file's `.rrd`
or `.aux` overviews are not read, so its `.ovr` is refreshed), and when the `.ovr` is not read as
the raster's overviews (unreadable, or of other bands or another data type).
Explicit compression applies to requested rebuilt levels. Updates retain
destination pixels outside valid source
coverage and refresh affected overviews unless `--no-update-overviews` is set.
Georeferencing moves change the affine transform and CRS without resampling;
`--t-srs` conflicts with other edits, and requires `--error-threshold` to write.
A raster without a geotransform of its own (unreferenced, or georeferenced by
ground control points) cannot be moved. With `--like`, a template without a
geotransform gives its GCPs, or no georeferencing, instead of a unit-pixel grid.

In-place operations require writable little-endian GeoTIFFs. `overviews --external` writes only
the `.ovr` sidecar, so the GeoTIFF may be read-only, as with `gdaladdo -ro`; its directory must be
writable. A GeoTIFF with a `.msk` sidecar mask also gets the mask's overviews in the `.msk.ovr`,
as GDAL builds them, which the `.ovr` levels take as their masks; a failure or cancellation leaves
both sidecars as they were. A new sidecar is a BigTIFF when its images take more than about 4 GiB, and an
existing classic TIFF sidecar that would grow past 4 GiB is refused. Updating a COG
requires `--ignore-cog-layout-break` and can invalidate its optimized layout.
Edits use a temporary file and rename; a failure before replacement preserves
the original. A tag of a field type the TIFF specification does not define is
refused rather than dropped from the rewritten file. Updating external overviews
occurs after the base TIFF commits, so an error there can leave stale overviews.
Update working buffers span full-width rows intersecting the update window; memory
can be large for wide rasters.

Raster update requires equal source/destination band counts and treats alpha as
an ordinary band; automatic RGB-to-RGBA alpha synthesis is not supported. Existing
per-dataset masks remain unchanged, as in the GDAL 3.13.3 update probes. Valid
values can saturate to integer type bounds or collide with destination nodata,
also matching those probes. Average updates between identical affine pixel grids use direct copying when
their origin offsets are integer to within 1e-7 pixels; fractional offsets retain
area-based resampling.
Min/max overview methods are Terrio extensions; GDAL 3.13.3 gdaladdo refuses them.
Complex bands (`CInt16`, `CInt32`, `CFloat32`, `CFloat64`) take nearest and average
overviews, internal or external, uncompressed or LZW, DEFLATE, PACKBITS or ZSTD. As in
GDAL 3.13 (`GDALResampleChunkC32R`), the average takes each part (real and imaginary) on
its own: unweighted windows, no nodata or mask, computed in `CFloat32` (so `CFloat64` and
`CInt32` parts round through `Float32`), and integer parts rounded half away from zero.
Min, max and mode, and partial refreshes (`--bbox`), are refused for complex bands.
A refresh over an extent (`--bbox` or `--like`), internal or external, is refused for a raster
without a geotransform of its own, as by GDAL 3.13.3 ("Dataset has no geotransform").

Raster in-place edits copy the whole TIFF, including for metadata-only changes, and
need free disk space for that copy. Symlink targets and mode bits are preserved;
replacement detaches hard links and does not preserve ownership, ACLs or extended
attributes. The containing directory must be writable. The TIFF is committed before
its histogram or external-overview sidecar: a later sidecar error can leave the TIFF
updated with an unchanged sidecar.

Building or wholly refreshing overviews reads the full-resolution sources the levels need
(the image, its mask, or both) once, forward, in full-width strips of whole blocks (about
64 MB of values at a time, and at least a row of blocks, which on very wide tiled rasters is
larger). Every level computed from full resolution is computed in that
pass: in GDAL's chunks of rows (`GDALRegenerateOverviewsEx`, 5 to 10 MB of values per
band), or in strips holding every source window (`GDALRegenerateOverviewsMultiBand`'s
schedule), with the pixels of a whole read. A level computed from the previous one reads
that level, held in memory. Memory is therefore bounded by a read strip, a chunk and the
levels: the first level (a quarter of the pixels for factor 2) and the one being computed,
or every level at once (about a third of the pixels for 2, 4, 8...) when GDAL computes
each from full resolution. That is the case for nearest overviews, and overviews of rasters
with a mask, which GDAL computes band by band: planar images, and uncompressed external
overviews of images without an alpha band. A striped TIFF is read in whole strips, so a
raster stored as a single strip is read whole. On a 16384x16384 Float32 DEM, five internal
levels peaked at 478 MiB instead of 4.1 GiB. Partial refreshes (`--refresh --bbox`,
`--like`) read the full-width rows over their region, and the whole image once when the
region spans its height. Overview and raster-update
arithmetic uses Float64 and warns for Int64/UInt64: values above 2^53 may lose precision,
including nearest/mode overviews. Raster update holds the warped window and the full
width of the destination rows it rewrites in memory.

## catalog

```sh
terrio catalog tiles.gti.gpkg mosaic.tif --cache-size 32
terrio catalog tiles.fgb window.tif --window 100 200 256 256 --stats
terrio info GTI:tiles.gpkg --json
```

GTI-compatible GeoPackage/FlatGeobuf indexes contain polygon footprints and a string
`location` field naming each source. Relative tile paths resolve against the index directory;
absolute paths, URLs and supported VSI references select those sources directly. GTI XML
`IndexDataset` likewise accepts a relative or absolute index path.
`GTI:` forces catalog interpretation; `.gti.gpkg`, `.gti.fgb` and GTI XML `.gti` files open
through ordinary raster APIs too. Indexes are local files; referenced tiles may be remote COGs.

The catalog retains one index reader and parsed schema, queries it spatially for each window,
opens only selected sources and
keeps a bounded LRU cache (default 32 datasets). Later sources in composition order overwrite
earlier ones;
`--sort-field FIELD` sorts ascending before composition, and `--sort-descending` reverses it.
Source nodata, dataset masks and zero alpha are transparent; TIFF/PNG alpha is detected from
the source, and `--alpha-band` or catalog color-interpretation metadata identifies it otherwise.
Nonzero alpha copies source values without blending. Mixed source CRSs are reprojected into the index CRS.

`--layer`, `--location-field`, `--sort-field`, `--tr X Y`, `--te XMIN YMIN XMAX YMAX`,
`--srs`, `--band-count`, `--ot`, `--nodata`, `--alpha-band`, `--cache-size` and `-r`
override catalog characteristics. GTI layer metadata and XML supply their equivalents;
missing resolution or band count requires inspecting one tile. GeoTIFF/COG pixels stay
lazy; other formats follow their existing readers. Complete metadata opens zero tiles at startup.
When a tile is inspected, its type and optional nodata/alpha can also be inferred. Otherwise,
output type defaults to Byte and output nodata/alpha comes from catalog metadata or explicit
options. Source nodata/alpha always controls tile validity when pixels are requested.
`--stats` with `--window` reports persistent index reader opens/queries, logical source opens,
cache hits, selected features, source pixels (excluding separate mask samples), warped destination
samples and peak cached datasets. Each tile is warped only over its intersection with the request.
Band-subset reads (including `translate -b`) load and warp only requested bands plus source alpha.
Generating output alpha needs validity from all source data bands; a separate dataset-mask request
likewise computes coverage from every data band, without allocating a final pixel mosaic.
Untagged extra source bands are ignored rather than treated as alpha. Whole mosaics write in strips.
Window buffers use fallible allocation so capacity errors return an error.

The supported GTI subset includes `IndexDataset`, `IndexLayer`, `LocationField`, sort order,
SRS, resolution, extent, band count/type/nodata and alpha color interpretation.
The `XSIZE`/`YSIZE`/`GEOTRANSFORM` metadata triplet (XML `XSize`/`YSize`/`GeoTransform`)
also defines a north-up grid. Sizes must be positive integers; incomplete triplets and rotated
output transforms are rejected. Tile sources
must provide affine geotransforms; pre-warp GCP/RPC or swath sources, or wrap them in warped
VRTs. Index and output CRSs must match; use `warp` on the catalog to change the output CRS.
Mosaic bands share one data type and nodata value; per-band nodata/type differences, nested GTI catalogs,
GTI SQL/filters, explicit GTI overviews, color-table expansion and rotated GTI output grids are
not implemented. Compositing uses f64; Int64/UInt64 values beyond 2^53 may lose precision.
Mark a TIFF alpha band on export with `--co ALPHA=YES` when needed.

Catalogs supplied with lazy raster handles retain their storage and read only selected source
windows. Sharing a handle serializes access to its reader and preserves masks, alpha and
overviews. Supplied handles remain alive with the catalog; the cache limit bounds selected
reader handles, not the caller-owned source map. Native supplied paths open only when selected
and close on eviction; encoded files open on first selection.

Catalog exports enumerate nested VRT references before creating their destination, including
supplied aliases, masks, dataset containers and archive files. Inventory errors and cyclic
references fail before opening the output. A destination within a referenced directory store
also triggers a completed read before writing. Supported container selectors are `NETCDF:`,
`HDF5:`, `ZARR:` and `GPKG:`; other driver-style selectors report an unknown inventory instead
of claiming they read no files. Materialize such a tile first when its provider cannot enumerate
its inputs. An encoded tile that previously failed to open also blocks whole-catalog
export, even when other windows remain readable; materialize a successful window first
to export only that data. Literal local filenames resembling selectors, such as
`DATA:1.tif`, must use an explicit filesystem path (`./DATA:1.tif` or an absolute
path) to disambiguate them from an unknown driver selector.
Remote VRTs require fetching their XML descriptions during export inventory;
ordinary remote raster pixels stay unread. Duplicate locations and shared nested VRTs are
inventoried once per export traversal; its metadata cache is released when the traversal ends.

Catalog mask caching retains at most 1 MiB of coverage. Larger mask requests return
their buffer directly and release the cache instead of retaining and cloning it.

## Raster/vector indexes and GTI creation

```sh
terrio raster-index tiles/ catalog.gpkg --recursive --filename-filter '*.tif' --absolute-path
terrio gti-create tiles/ catalog.fgb --filename-filter '*.tif' --absolute-path \
  --output-crs EPSG:4326 --resolution 0.001,0.001 --band-count 1 --ot Float32 \
  --nodata=-9999 --color-interpretation gray
terrio vector-index roads.gpkg counties.geojson index.gpkg --accept-different-schemas \
  --source-crs-field-name source_crs --output-crs EPSG:4326
```

`raster-index` writes affine corners when retaining the source CRS, and the
suggested warped-grid envelope when changing CRS; `gti-create` uses the same
operation with optional GTI virtual-raster metadata. `vector-index` writes one
layer-envelope polygon with `filename,layer_index` locations; `--dataset-name-only`
omits the suffix. `--source-layer-name` and zero-based `--source-layer-index` are
repeatable and select their union across all inputs without renumbering layers.
A selector absent from one input is allowed; absence from every input is an error. Different
vector schemas/CRSs are skipped with warnings unless accepted with the corresponding
flags (`--accept-different-schemas`, `--accept-different-crs`); an explicit `--output-crs`
reprojects corners. Empty vector layers are skipped. `--min-pixel-size` and `--max-pixel-size` on
`raster-index` and `gti-create` skip sources whose pixel size, `sqrt(envelope area / pixel count)`
in index coordinates, falls outside the range.

Inputs can be files, local directories, explicitly slash-terminated VSI directories,
or `@FILE` lists. Directory scanning supports `--recursive` and repeatable case-sensitive
`--filename-filter` patterns (`*` and `?`). `--absolute-path` stores absolute local paths. Otherwise, relative native path
inputs are resolved relative to the written index directory, even when it differs
from the working directory. In-memory source mappings keep their explicit stored
locations verbatim; supply locations appropriate for the eventual catalog directory.
Remote locations keep their query parameters, which can include access credentials;
a warning is emitted without printing them. Use credential-free references and
environment credentials when sharing catalogs. Signed-source open/list errors
also omit query-bearing driver diagnostics.
Raster `--skip-errors` skips unreadable inputs with a warning. Invalid options
and typed-metadata conversion failures remain errors. Scanning without
a filename filter is strict, as in GDAL: unrelated files and sidecars can fail
the run. Use a filter or raster `--skip-errors` for mixed-content directories. Lazy-capable raster
readers only inspect headers. Local GeoPackage/FlatGeobuf vector inputs use cached
bounds when present; these cached bounds are trusted, so stale source extents must
be refreshed before indexing. Other paths, including remote datasets, scan features in chunks where supported.

Both index commands support `--location-name`, `--output-layer`, `--output-crs`,
`--source-crs-field-name`, `--source-crs-format auto|WKT|EPSG|PROJ`, `--format`
and repeatable `--metadata KEY=VALUE`. Raster layer names default to the output
basename; vector layer names default to `tileindex`. These defaults also apply to Python
and JavaScript serialization; before a raster index is given an output filename,
its in-memory layer uses the placeholder `tileindex`. Explicit names are retained. Without an explicit target CRS, raster indexes skip incompatible source CRSs
unless a source-CRS field is requested; with that field, they retain original
coordinates and warn, matching GDAL. Supply a target CRS for a usable mixed-CRS catalog. Raster reprojection indexes the suggested warped-grid envelope, as GDAL 3.13
does. Accepted mixed-CRS vector inputs retain original coordinates and warn;
request a source-CRS field to retain their identity, or an output CRS to reproject.
Consumers of mixed native-coordinate footprints must honor the per-feature CRS;
the layer CRS alone does not describe every footprint. Vector reprojection transforms envelope corners without densification. Both
require known source CRSs. For nonlinear transformations, vector corner envelopes
can underestimate curved edges and miss features in spatial queries. Keep the
source CRS, or construct densified footprints, when full edge coverage is required.

Raster pixel-size filters use `sqrt(envelope_area / source_pixel_count)` after
reprojection, including rotated rasters. The area uses the suggested warped-grid
envelope, while the pixel count remains the original source width times height. Repeatable `--fetch-metadata KEY,FIELD,TYPE` copies header
metadata as String, Integer or Real; the reserved GDAL key `{PIXEL_SIZE}` selects the computed size.
Missing metadata becomes null; invalid numeric metadata is rejected. Integer
`{PIXEL_SIZE}` fields truncate toward zero, matching GDAL. Non-finite Real metadata
follows the output driver's representation; GeoPackage stores NaN as null, as GDAL does.
GTI options
include `--resolution x,y`, `--bbox xmin,ymin,xmax,ymax`, `--ot`, `--band-count`,
repeatable/comma-separated `--nodata`, `--color-interpretation` and `--mask`.
Nodata/color lists must contain one value or one per output band, inferred from
the first source when `--band-count` is omitted. With explicit GTI characteristics,
included sources must provide at least that many bands; a smaller explicit output
count selects the leading bands. Ordinary footprint inventories retain heterogeneous
band counts with a warning, as GDAL does; they may require `--band-count` for GTI
pixel reads. Palette-to-RGB band expansion is not performed by the index writer. GeoPackage/FlatGeobuf preserve GTI metadata; open them with GDAL as `GTI:catalog.gpkg`
or `GTI:catalog.fgb`. For relative tile references in GDAL 3.13.3, use
`gdal raster info --if GTI catalog.gpkg` (or `gdal.OpenEx(..., allowed_drivers=["GTI"])`):
that version has a `GTI:` prefix resolution bug during pixel reads. Terrio resolves
these references directly against the index directory. Custom raster location fields are recorded in `LOCATION_FIELD`.

This release creates new indexes and atomically replaces single-file outputs with
`--overwrite`. Indexed source paths and aliases cannot be replaced, including
files opened through Python mapping values whose stored labels differ from their
paths. Unreadable inputs skipped by `--skip-errors` remain protected too.
Shapefile outputs
publish all components from staging and require a new basename even with `--overwrite`;
`.shp.zip` writes an archive. GTI/custom metadata require GeoPackage or FlatGeobuf.
Append/update, layer replacement, STAC-GeoParquet profiles, XML companion output and
GDAL-specific creation options are outside this supported subset. Shapefile field
width/type limits still apply. The three commands are also exposed as MCP tools.

Palette commands reject masked PMTiles/MBTiles outputs, including materialized
results, because these writers cannot retain the separate dataset mask.
GeoTIFF/COG preserve it.

Palette text/XML channels outside 0–255 are rejected. GDAL 3.13.3 wraps invalid
RGB text channels; Terrio deliberately rejects those malformed inputs. Text
Color-file XML is limited to 65,536 elements and 256 nesting levels; color files are limited to 10 MiB while streaming, including when their size
is unavailable.

## Separate-file raster tiles

`terrio tile INPUT OUTPUT_DIR` writes separate `z/x/y.png` tiles. The default
`WebMercatorQuad` grid uses EPSG:3857; `--tiling-scheme WorldCRS84Quad` uses
longitude/latitude with two columns at zoom zero, and `--tiling-scheme raster`
retains a north-up source grid. `--convention tms` reverses filename rows while
retaining the same pixel grids. `--tile-size`, `--min-zoom`, `--max-zoom` and
`--min-x/--max-x/--min-y/--max-y` restrict generation. Coordinate restrictions
use top-origin coordinates at the maximum zoom, including with TMS filenames. Restrictions that do
not intersect the input are an error unless `--no-intersection-ok` allows an empty result.

```sh
terrio tile rgb.tif tiles --min-zoom 5 --max-zoom 8 --resampling nearest
terrio tile dem.tif dem-tiles --tiling-scheme raster --format GTiff --tile-size 512
terrio tile rgb.tif tiles --resume
terrio tile rgb.tif ignored --dry-run
terrio mosaic --nodata 0 @files.txt mosaic.vrt
terrio tile mosaic.vrt tiles --format WEBP --min-zoom 0 --max-zoom 18 --convention tms
```

PNG and WebP (`--format WEBP`, lossless) require Byte gray/RGB/palette input,
optionally with alpha; scale other inputs first, or select `--format GTiff` to
retain their types and bands. WebP stores gray tiles as RGB, and omits the alpha
band of a fully opaque tile, so `--add-alpha` is refused with WebP. KML publication refuses
WebP tiles, which Google Earth ground overlays do not display.
PNG tiles get alpha for nodata, dataset masks and padded edges. Each color
channel's nodata is excluded before interpolation; the pixel remains opaque when
other channels are valid. GeoTIFF outputs without alpha retain dataset masks and
exclude masked samples from resampling. Fully opaque
tiles omit automatic alpha unless STACTA publication requires a uniform band
count; `--add-alpha` retains it on every tile and
`--no-alpha` removes it. `--output-nodata` sets invalid-pixel backgrounds,
including the color beneath fully transparent pixels when alpha is enabled. With `--no-alpha`, invalid image pixels become the background;
PNG has no separate validity mask. A gray PNG with explicit output nodata uses
a `tRNS` transparency entry; every sample equal to that background value becomes
transparent, including valid samples. Retain alpha with `--add-alpha` when valid
data can equal the background value. RGB PNG does not use `tRNS`;
retain alpha for RGB transparency.
Like GDAL, plain GeoTIFF tiles without explicit output nodata use zero padding
while retaining source nodata tags. `--skip-blank` omits fully transparent/nodata-only tiles, including
without alpha (GDAL 3.13.3 can retain zero-filled nodata-only tiles with
`--no-alpha`). GeoTIFF mask/blank processing uses a separate validity rendering
pass. Non-nearest validity uses the maximum contributing source density, which
can mark more edge pixels valid than a GDAL interpolating alpha warp; exact mask
agreement is validated for nearest. It can read source windows again while retaining the same buffer budgets.
PNG output contains image pixels only, without world files, CRS sidecars or
web viewers. The `--dry-run` JSON includes `crs` and the grid for georeferencing;
`crs` is an authority code or full definition, and is null for an unknown source
CRS on a raster grid.
GeoTIFF tiles embed their grids and CRS. Distinct per-band nodata requiring PAM
sidecars is currently refused for GeoTIFF folder output. The same restriction
covers a shared Float32 nodata value whose raw value cannot be represented as
Float32 (for example `-999.9`), because retaining it also requires PAM. Use an
exactly representable nodata value or translate it before folder tiling when the
output retains a nodata tag. With alpha enabled, the explicit background may
round to Float32 because validity is encoded by alpha and no nodata tag is written.
Alpha uses 255 for full opacity for Byte, 32-bit integer and floating-point
samples, 65535 for UInt16 and 32767 for Int16, following
[GDAL's warp alpha defaults](https://gdal.org/en/stable/doxygen/structGDALWarpOptions.html). Floating
alpha fractions are retained in typed GeoTIFF tiles; GDAL 3.13.3's tile writer
can quantize such alpha samples to integers.

Maximum-zoom resampling defaults to cubic; `--overview-resampling` selects the
method at lower zooms. The maximum zoom is rendered from the source, and by
default (`--overview-source tiles`) each lower-zoom tile resamples the four tiles
below it, as GDAL builds its overview tiles. Tiles are generated depth first, so
at most four tiles per zoom level are held in memory, besides the tiles rendered ahead
(at most two per thread: the maximum-zoom tiles by default, every tile with `--overview-source source`), and every source window is the size of one
maximum-zoom tile: a mosaic without overviews (such as a VRT of
thousands of files) can be tiled from zoom 0. The exception is a resumed run that
rebuilds a missing parent from the source (see `--resume` below), whose window
is the parent's full footprint. A tile at a resampling-kernel's
edge sees only its four children, not their neighbors. Children outside the plan
count as invalid, including those that `--min-x/--max-x/--min-y/--max-y` exclude, so a
parent straddling a coordinate limit is partly transparent, as in GDAL; select
`--overview-source source` to render such parents from the full source. `--overview-source source`
renders every zoom directly from the source (using its stored overviews when
appropriate), whose source windows grow fourfold per zoom level without
overviews and can exceed the 64 MiB window budget. Image/alpha
tiles support nearest, bilinear, cubic, cubicspline, lanczos and average;
plain GeoTIFF tiles also support the warp engine's statistical methods.
Interpolating kernels use premultiplied alpha; exact GDAL agreement is currently
validated for nearest-neighbor tiling, including pyramids built from tiles. With
bilinear resampling, lower zooms built from tiles differ from GDAL 3.13.3's by up
to a few levels on some pixels. Affine georeferencing is required;
global schemes also require a known source CRS;
image/alpha tiles refuse Int64/UInt64 input to avoid float conversion losses;
additional GDAL matrix sets are not currently implemented. Publication companions
and the separate `retile` layout are described below.

Rendering holds one output tile and bounded source windows. By default a decoded
source window may use at most 64 MiB and the output buffer 256 MiB; requests
exceeding those limits fail before the source window read. Decoder caches,
already-loaded sources and PNG/GeoTIFF encoder buffers are additional. A plan
exceeding `--max-tiles` (default one million) is rejected before rendering.
`--dry-run` reports a metadata-only plan, including CRS, and validates format,
resampling, alpha and output-nodata choices available from that metadata. The
maximum tile count, source reads and encoding checks are enforced during generation.

Output directories must be new unless `--resume` is given. Existing files are
never overwritten; resume trusts existing tiles without validating their
contents or options. Symlinked descendant paths are refused. A failure can leave
completed tiles and unfinished hidden temporary files. Each final filename is
published atomically only after its contents are synced; resume ignores unfinished
temporary files and fills the missing tiles. Use a fresh directory when
changing generation options. The caller must control the output tree throughout
generation; hostile concurrent replacement of its directories requires separate
filesystem confinement. Atomic publication requires hard-link support on the
output filesystem; unsupported filesystems return an I/O error. File contents
are synced before publication; power-loss durability of directory entries is
not guaranteed.

On resume, tiles missing below an existing tile are filled too. A missing
lower-zoom tile is rebuilt from the existing tiles below it (decoded from their
files), or from the source when their files do not record which pixels are valid:
tiles without alpha, including plain GeoTIFF tiles, whose padding is not data.

Directory writes require a native filesystem; WebAssembly callers use the
incremental tile sink instead. The command is also the MCP `tile` tool. Rust callers use
`ops::raster_tile::{plan, generate, to_directory, FolderSink, TileOptions}`.
Python `terrio.raster_tiles(source, output, **options)` accepts a raster path or
an open `Raster`, including lazy rasters. Options use snake_case; grid options
are nested, for example `grid={"tile_size": 128, "min_zoom": 0}`. Pass
`dry_run=True` for the plan or `resume=True` to fill missing files.
JavaScript `planRasterTiles(input, options)` returns the plan and
`rasterTiles(input, options, onTile)` calls the synchronous
`onTile(relativePath, Uint8Array)` callback once per encoded tile. JavaScript
options accept camelCase, including `grid: {tileSize: 128, minZoom: 0}`. Uploaded
bytes and shared `Dataset` handles retain window reads. A thrown callback stops
generation and is rethrown with its original JavaScript value; consumers are responsible for saving files and for any bytes retained
by their callback.

For the raster tiling scheme, lower zooms floor-divide source dimensions by the
decimation factor, with a minimum of one pixel, matching GDAL 3.13.3. When a
dimension is at least that factor, trailing native rows/columns that do not fill
a decimated pixel are outside that lower zoom. Maximum zoom covers the full
source. Output edge tiles may include padding.

### Publishing folder tiles

```sh
terrio tile input.tif published --webviewer all --kml \
  --url https://example.org/maps/published/ --title "Imagery"
```

`--webviewer` accepts `none` (default), `all`, `leaflet`, `openlayers`, `mapml`
or `stac`. `all` selects the companions applicable to the chosen grid. Leaflet
requires a global PNG or WebP grid; OpenLayers supports PNG and WebP grids, including raster
grids with unequal X/Y resolution. MapML requires global XYZ tiles. STACTA
(`stacta.json`) requires XYZ, a known CRS, square pixels, blank tiles retained and PNG or GTiff tiles, and can be reopened
as a raster. Leaflet/OpenLayers pages fetch pinned public library distributions.
Serve the generated directory over HTTP to view it in a browser.

`--kml` requires a known CRS and writes `doc.kml` plus tile overlays and child
links for either XYZ or TMS. `--url` names the tile directory itself; no output
basename is appended. Omit it for relative links. `--copyright` supplies plain
text attribution. Titles and attribution are escaped for HTML/XML.
`--mapml-template FILE` reads template contents; Python/JavaScript instead pass
the contents as `publication.mapml_template` / `publication.mapmlTemplate`.
Substitution is single-pass, so placeholders inside a title remain literal.

Python and JavaScript accept these options in a nested `publication` object,
for example `publication={"viewers": ["all"], "kml": True}` in Python.
The JavaScript callback receives companion files as well as encoded tiles.
Unsupported explicitly requested companions fail during planning. Publication
metadata is bounded to 16 MiB per file, strings have individual limits, and root
KML links are limited to 20,000. Resume preserves existing companions as well
as images; use a new directory after changing options.

## retile

```sh
terrio retile west.tif east.tif -o retiled --tile-size 512 512 \
  --overlap 16 --levels 3 --resampling bilinear \
  --csv tiles.csv --tile-index tiles.gpkg
terrio retile input.tif -o retiled --row-directories --pyramid-only --levels 2
```

`retile` implements `gdal_retile` file layouts through the shared Rust engine
and the MCP `retile` tool. Inputs must have north-up affine grids, matching CRS
and band counts, and noncomplex samples. `--source-srs` assigns a CRS without
reprojecting; use `warp` for reprojection. Later inputs overwrite earlier
inputs, including nodata. Physical dataset masks are ignored, matching classic
`gdal_retile` behavior.

Files use `PREFIX_ROW_COLUMN.tif`, with one-based, zero-padded row/column numbers
from the top left. The prefix defaults to the first input's filename stem.
Level zero is in the root; additional levels use `1/`, `2/`, etc.
`--row-directories` instead writes `LEVEL/ROW/PREFIX_ROW_COLUMN.tif`, including
level zero. Edge tiles are cropped. `--overlap` must be smaller than both tile
dimensions. Each pyramid level floor-divides the original dimensions by its
power of two; levels yielding zero width or height are rejected.

Pyramids sample the preceding emitted level, with interpolation clipped to the
tile footprint. Stored input overviews are ignored. `--pyramid-only` starts with
level one sampled from the original mosaic. Supported resamplers are nearest
(default), bilinear, cubic, cubicspline and lanczos. `--format` accepts GTiff
or COG; `--output-type` changes sample type, and repeatable `--co NAME=VALUE`
supplies writer options. Same-type aligned base tiles preserve native UInt64
values. Source band scale/offset, descriptions, units and statistics are not
copied; output color defaults, palette and nodata follow the retile policy.

`--csv NAME.csv` creates a per-level filename/extent table, with `;` by default
and `--csv-delimiter` for another single character. `--tile-index` accepts a
`.shp`, `.geojson` or `.gpkg` basename; `--tile-index-field` defaults to `location`.
Index filenames are relative to the level directory. Metadata is limited to
100,000 records per level and CSV files to 16 MiB. `--max-tiles` defaults to one
million; `--dry-run` validates metadata and reports the layout without reading
pixels. Directory publication and `--resume` follow the same rules as `tile`.
Missing pyramid tiles read existing parent files, so resumed parents must match
the expected dimensions, bands and type.

Rendering uses bounded source windows and a parent cache limited to 64 MiB and
256 tiles, in addition to one output tile and decoder/encoder buffers. Planning checks the output and
direct base-copy buffers from metadata, using cropped edge dimensions. Resampled
source and previous-level windows retain a 64 MiB per-window runtime limit; a
dry-run does not preflight every adaptive resampling window. Reduce tile sizes
if sampling exceeds that limit. Native
directory output reads emitted parent files after eviction. Each cached parent
is decoded from its emitted encoding, adding a decode pass so higher levels
see the actual samples, including lossy writer effects. Write-only callback
sinks regenerate evicted parents; callbacks can supply read-back to avoid this
additional work. Inputs must remain unchanged throughout generation, including
across callbacks. Write-only regeneration assumes stable source samples; supply
parent read-back when emitted parent bytes must be reused independently of the
source. No full input mosaic is materialized.

Rust exposes `ops::raster_retile::{plan, generate, to_directory, RetileOptions,
RetileSource}`. Python `terrio.retile(source_or_sources, output, **options)`
accepts paths or open rasters, including lazy readers; options use snake_case,
with `dry_run=True` and `resume=True` as native controls. JavaScript exposes
`planRetile(inputs, options)` and `retile(inputs, options, onFile, readFile?)`.
Inputs are uploaded bytes, shared datasets or arrays of them; options accept
camelCase. Both callbacks are synchronous. `onFile(path, Uint8Array)` stores
each image/index/CSV file; optional `readFile(path)` returns earlier bytes or
null. Callback exceptions propagate unchanged. JavaScript does not implement
native filesystem resume.

GDAL 3.13.3 real-data comparisons cover 28 Landsat/USGS DEM cases, including
overlap, row directories, three recursive levels, all resamplers, COG and Byte
output. Fourteen are exact. The other fourteen explicitly account for GDAL's
six-decimal input-index origin rounding; bilinear DEM differences are bounded
to one Float32 ULP (287 samples, maximum absolute delta 0.000244140625).
The GDAL COG retile path incorrectly converts Float32 elevations through Byte;
that defect is independently verified before using GDAL GTiff retile as the
sample oracle. Native COGs preserve the elevations and pass full COG validation.

## RPF table of contents

`terrio rpftoc-create INPUT [OUTPUT]` indexes existing CADRG frames recursively,
without decoding compressed pixel components. `OUTPUT` defaults to `INPUT/A.TOC`.
The command is also an MCP tool. It supports `--scale`, `--producer-id` (five
printable ASCII bytes), `--producer-name` (27), `--country-code` (two uppercase
letters), `--classification U|R|C|S|T` and `--overwrite`. The index classification must be
at least as high as every indexed frame. Scale is inferred per
series unless overridden; mismatched corners, intervals or zones fail validation.
The JSON report includes frame/group counts, skipped non-frame candidate counts,
metadata bytes read and output size. On Unix, new output follows the process
umask; overwrites preserve the existing file mode. `--overwrite` replaces any
existing file at OUTPUT, not only a TOC; input frames remain protected.

The output parent must be the input directory or an ancestor. This preserves safe
relative frame paths, including when the TOC is placed above a nested frame tree.
`INPUT` and `OUTPUT` are local paths: an object or a URL (`s3://`, `https://`...) is
refused before anything is read or written.
Symlinks and non-NITF 2.0/2.1 candidates are skipped; the latter are counted in
`skipped_files`, along with previous TOC indexes other than the selected output.
Malformed supported input NITF frames fail validation. Explicit overwrite may
replace a malformed file at the selected output path; validated input frames
remain protected. An output
cannot replace an input frame. Frame path
components must be UTF-8 and cannot contain `:`, backslashes or NUL bytes.
Unrepresentable paths fail rather than being silently omitted. Components ending
in dots or spaces, or reserved Windows device names such as `CON`, `NUL`,
`COM1` and `LPT1` (including extensions), are rejected to follow
[Windows filename conventions](https://learn.microsoft.com/en-us/windows/win32/fileio/naming-a-file#naming-conventions).
Duplicate paths or grid cells within one scale/zone are rejected. File opens
refuse symlinks and verify the inventoried file identity before reading metadata. Validation
finishes before atomic publication; an existing TOC is preserved on errors.
CADRG NITF 2.0/2.1 metadata and northern/southern ARC/polar grids are supported;
CIB, other RPF products and TRE overflow chains are unsupported. A recognized
NITF candidate that is unsupported or malformed aborts the run before publication;
it is not counted as a skipped non-NITF file. Declared NITF file size must match
the actual size, so truncation after metadata is detected without reading pixels.

Unreadable directories fail the whole scan rather than publishing an incomplete
inventory. Select a CADRG frame tree, rather than an entire drive root.

Native creation requires a stable local directory tree: callers must synchronize
concurrent changes to input and output directories. File identity checks detect
replaced frames; they do not make pathname traversal or publication a confinement
boundary against other local writers. Atomic overwrite preserves Unix mode bits;
it creates a replacement file and does not preserve ownership, extended ACLs or
other extended attributes. Applications requiring those properties should manage
publication of `rpftoc_bytes` themselves. Limits include
100,000 candidate frames (an inspection safety cap, not serializable capacity),
200,000 directory entries, 64 directory levels, 1 MiB
NITF headers, 64 KiB location tables and a 99,999-byte encoded TRE payload.
Large indexes must be partitioned by the caller. Historical polar nominal
interval fields are normalized from the scale and verified frame geometry.

The nominal scale catalogue retains fractional scales such as `WI` at 3.5M.
GDAL 3.13.3 truncates that catalogue value to 3M, producing incorrect index
georeferencing; comparisons use its explicit `--scale 3500000` reference instead.

## Palette conversion

`terrio rgb-to-palette INPUT OUTPUT` quantizes Byte RGB imagery with GDAL's
median-cut palette generation and integer error diffusion. `--color-count 2..256`
(default 256), `--bit-depth 5|8` (default 5), `--no-dither`, `--color-map FILE` and
`--output-nodata INDEX` control generation/mapping. Color count applies only to
generated palettes; when `--color-map` supplies a table, that table determines
the color count and `--color-count` is ignored. A color map can be an indexed
raster, indexed GDAL/GRASS text, RGB GMT CPT (with a `# COLOR_MODEL = RGB` header) or QGIS QML/QLR file. RGB color
interpretations select the channels when present; otherwise the first three
bands are used. Shared RGB nodata excludes pixels from palette generation. If no shared RGB
nodata value exists, dataset masks (or alpha validity) select valid pixels. This
precedence follows GDAL; masks do not add exclusions when shared RGB nodata exists.
Explicit Python/JavaScript masks use this same precedence.
Indexed CPT tables retain declared segment endpoints; interior indices are padding,
matching GDAL palette conversion. DEM color relief interpolates ramps separately.
UTF-8 BOM-prefixed QGIS XML is recognized without a QML filename hint.
GDAL also tests vertically diffused RGB values for nodata, so a valid near-black
pixel can become nodata after dithering. An automatically generated palette reserves index
zero for invalid pixels; a supplied map uses invalid-pixel handling only when
`--output-nodata` is given, following GDAL. Reserving a nodata index inserts
a table slot, shifts later entries and drops the old last entry if the table
would exceed 256 entries; this also follows GDAL for supplied palettes. A nodata
index beyond the table pads it with transparent black, and valid pixels may map
to those padding entries, as in GDAL's virtual output. GeoTIFF normalizes their
alpha to opaque unless the entry is the declared nodata index.

`terrio palette-to-rgb INPUT OUTPUT [--rgba]` expands indexed pixels to three
or four Byte bands, and `terrio attach-palette PALETTE INPUT OUTPUT` replaces a
Byte/UInt16 raster's table without changing its indices. Expansion/attachment
preserve dataset masks in returned handles and GeoTIFF/COG outputs; other
formats omit separate masks. Source nodata becomes transparent on RGBA expansion;
unmapped indices become black in RGB and transparent black in RGBA. GeoTIFF stores RGB table entries and nodata
transparency; arbitrary per-entry alpha requires a format such as PNG.

All three commands accept raster output options and require `--overwrite` to
replace an existing output. Inputs and their local symlink/hard-link aliases are
protected from replacement. These operations currently materialize the full
input/output. They do not append subdatasets, execute GDALG pipelines or support
non-Byte RGB quantization. QGIS XML alpha values are honored explicitly, rather
than reproducing GDAL 3.13.3's XML alpha parsing bug.

Rust exposes `ops::palette`, Python exposes `rgb_to_palette`, `palette_to_rgb`,
`attach_palette`, `read_color_table`, and JavaScript exposes `rgbToPalette`,
`paletteToRgb`, `attachPalette`, `readColorTable`. Python accepts paths and Raster
objects; JavaScript accepts Dataset objects/uploaded files and color-file text
or RGBA arrays. CLI commands are also available through MCP.

## blend

`terrio blend COLOR OVERLAY OUTPUT --operator multiply --opacity 75` composes
same-sized Byte images by pixel position. CLI/MCP `blend`, Rust
`ops::blend::blend`, Python `terrio.blend(src, overlay, dst=None, operator=..., opacity=...)`
and JavaScript `blend(src, overlay, {operator, opacity})` share the implementation.

Operators are `src-over` (default), `hsv-value`, `multiply`, `screen`, `overlay`,
`hard-light`, `darken`, `lighten`, `color-dodge` and `color-burn`. Opacity is an integer
percentage from 0 to 100 (default 100). One/two bands mean gray/gray-alpha;
three/four mean RGB/RGBA, independently of color interpretation tags. GeoTIFF and
PNG indexed images expand their palettes to RGBA. HSV requires RGB/RGBA color
input; darken/lighten require equal color channel counts. Other types and complex
images are refused. No alignment or reprojection is performed: prepare matching
inputs with `warp` first. Transparency uses alpha; nodata and separate masks do
not affect composition, matching GDAL. Palette expansion uses palette transparency
and makes the palette nodata entry transparent.

Output band count follows the color input, except multiply/screen/overlay/hard-light
swap inputs when the overlay has more bands, as GDAL does. Output CRS and transform
follow that effective color input. Outputs have color interpretations but no nodata,
packing scales or descriptive metadata. Inputs and output are materialized in memory;
this command does not offer GDAL's lazy GDALG pipeline output or append-as-subdataset
mode. Standard raster format/compression/creation options apply.

GDAL 3.13.3 has unsafe optimized paths when a non-swapping operator receives more
overlay bands than color bands, and treats gray-alpha channels inconsistently in
`src-over`. Terrio uses explicit gray/alpha semantics for these inputs. Conformance
expands those reference inputs to RGBA and selects the corresponding output channels;
it does not compare against GDAL's corrupted or misinterpreted output. GDAL's HSV
fast path can repeat the first alpha row; Terrio retains the complete base alpha.
Reference source-over and HSV reads use individual bands of a lazy GDALG
pipeline to avoid those fast paths. The other operators use whole-dataset
reference kernels: GDAL 3.13.3's generic per-band kernels process only the first
sample.

## calc

```sh
terrio calc -A INPUT [--A_band N] [-B INPUT ...] --calc EXPR [--calc EXPR...] OUTPUT [options]
```

The arguments of `gdal_calc.py` work as they are (`-A file --A_band 2`, `--outfile`), and inputs
can also be named freely with `--input NAME=PATH` and `--input-band NAME=N`. Expressions use NumPy
syntax: `+ - * / // % **`, comparisons, `& | ^ ~`, `and`/`or`/`not`, and functions (`where`,
`clip`, `minimum`, `maximum`, `min`/`max` of several values, `abs`, `sqrt`, `exp`, `log`, `log10`,
trigonometric functions, `floor`, `ceil`, `round`, `isnan`, `logical_and`..., also written
`numpy.where` or `np.where`), `A.astype(float32)` and the constants `pi`, `e`, `nan`, `inf`.
Nothing else is evaluated. Values follow NumPy's typing rules, as in `gdal_calc.py`: integer
arithmetic wraps around (`A + B` of two Byte bands is Byte), `/` gives float64, and Python
numbers adapt to the array's type. A repeated `--calc` gives one band each. Options: `--type`,
`--NoDataValue` (or `none`), `--hideNoData`, `--extent union|intersect|ignore|fail`, `--projwin`,
`--allBands NAME`, `--projectionCheck`, and the output format options. Any input pixel equal to
its nodata value gives an output nodata pixel.

GeoTIFF inputs (COGs included) are read, and a GeoTIFF or COG is written, a strip of rows at a time,
so memory does not grow with the raster's height. The inputs are held whole when one is of another
format (a VRT, for example), when they must be aligned (`--projwin`, or `--extent union|intersect`
with inputs of different extents) and when the output is one of them; outputs of other formats are
gathered before they are written.

## reclassify

```sh
terrio reclassify nlcd.tif groups.tif -m "11=1;[21,25)=2;[41,44)=4;DEFAULT=0"
terrio reclassify dem.tif zones.tif -m "NO_DATA=0;[0,1500)=1;[1500,inf)=2" --ot Byte
terrio reclassify nlcd.tif groups.tif -m @mapping.txt
```

Mapping files must be regular files; directories, FIFOs and pipe-based process substitution are refused.

As `gdal raster reclassify`, with GDAL's mapping syntax in `-m`/`--mapping`: `from=to` entries separated by `;`.
`from` is a value, an interval (`[a,b)`, `(a,b]`, `(-inf,b]`, `[a,inf)`...), `NO_DATA` (the
band's nodata value), `NAN` or `DEFAULT` (any other value); `to` is a value, `NO_DATA` or
`PASS_THROUGH` (the value unchanged). Intervals must not overlap. `@file` reads one entry per
line; leading spaces and `#` comments are removed. A value that no entry maps, or an output value
the output type cannot represent exactly, is an error. `--ot` is the output type (by default the
input's). The output keeps each band's nodata value; like GDAL's, it has no color table, band
descriptions or scales. Like GDAL 3.13.3, `NO_DATA` intervals with NaN nodata
can fail overlap validation and do not match NaN pixels: `NO_DATA=0;DEFAULT=PASS_THROUGH`
leaves NaN unchanged. Use `NAN` as the source mapping key for NaN pixels.
As with `unscale`, retained nodata pixels are clamped when the output type cannot hold
the original nodata declaration; choose a suitable output type to preserve their validity.

## unscale

```sh
terrio unscale packed.tif physical.tif
terrio unscale packed.tif physical.tif --ot Float64
```

As `gdal raster unscale` (`gdal_translate -unscale`): each band becomes `value * scale +
offset` with its own scale and offset (GeoTIFF band scales and offsets, netCDF `scale_factor`
and `add_offset`; bands without them are converted unchanged). `--ot` is the output type,
Float32 by default (Float64 for Float64 inputs). Nodata pixels keep the band's nodata value,
which the output declares unchanged, and the output has no scale or offset. Values are computed
and rounded as GDAL's virtual rasters compute them: working pixels are Float32 unless the input
or output is a 32- or 64-bit integer, or the output is Float64. A Float64 input with
`--ot Float32`, Byte or Int16 still uses Float32 working pixels, matching GDAL 3.13.3.
Byte outputs round half up. Complex bands are not
supported. As in GDAL 3.13.3, if the output type cannot represent the original nodata
value, pixels are clamped to that type while the original nodata declaration is retained
(for example, nodata -9999 becomes a zero pixel in Byte output, still tagged -9999).
Choose an output type that can hold the nodata value when those pixels must remain invalid.
The standard raster output options apply.

## nodata-to-alpha

```sh
terrio nodata-to-alpha landsat.tif landsat_rgba.tif
terrio nodata-to-alpha image.tif out.tif --nodata 0 --nodata 0 --nodata 0
```

As `gdal raster nodata-to-alpha`: the bands are copied without nodata values and followed by an
alpha band of their type, 0 where the first band's mask is 0 and 255 elsewhere (Int8 alpha
saturates at 127, as GDAL converts it). The mask is the first band's nodata value; one
`--nodata` overrides the value used for the first-band mask; other bands do not
participate in that mask. One `--nodata` per band (`nan`, `inf` and `-inf`
are accepted) makes a pixel transparent only where every band has its value, as GDAL's
`NODATA_VALUES`. Without explicit `--nodata`, a raster whose first band has no nodata
value, or that already ends with an alpha band (two or four bands), is copied unchanged.
Explicit nodata adds a new alpha band even to RGBA input, matching GDAL 3.13.3. Copied
bands retain their scales and offsets, including driver-recorded packing. Internal and `.msk`
masks are not used.
The result is an owned raster held in memory. An unchanged result also clones the input's
pixel buffer; this path does not stream file conversion.

## fill-nodata

```sh
terrio fill-nodata dem.tif filled.tif --max-distance 100 --smoothing-iterations 1
terrio fill-nodata image.tif filled.tif --band 2 --mask validity.tif --interpolation nearest
```

Fills holes in one band using GDAL's four-quadrant inverse-distance (`inv_dist`, the
default) or nearest interpolation. The output contains the selected band, retaining its
type, nodata, georeferencing, description, unit, scale, offset, color table and metadata items,
except the statistics, which no longer describe it (GDAL 3.13.4 keeps them, and drops the unit).
Valid source pixels are preserved exactly. The mask's
first band is zero at holes and nonzero at donor pixels; without `--mask`, the source's
internal/sidecar validity mask is used, otherwise its nodata value. Mask dimensions must
match the input; mask georeferencing is ignored. `--max-distance` is in pixels (100 by
default, 0 for unlimited search). `--smoothing-iterations` applies 3×3 mean-filter passes
only to filled pixels, leaving the first/last rows unchanged as GDAL does. Formats that support
lazy band reads load only the selected band into memory and fill it in place (formats that
decode eagerly still load every band before filling); interpolation uses Float32 samples,
including for Float64 rasters.
For nearest interpolation, GDAL's search fringe can write zero where the closest
quadrant candidate is less than one pixel beyond the distance limit; Terrio follows
that behavior. Complex bands are unsupported. Standard raster output
options (`--format`, `--compress`, `--co`, etc.) apply.

## interpolate-na

```sh
terrio interpolate-na dem.tif filled.tif --method linear
terrio interpolate-na image.tif filled.tif --band 2 --mask validity.tif
```

Fills the missing pixels of one band from all its valid ones, without a search distance, as
rioxarray's `interpolate_na` does. `--method` is `nearest` (the default, which keeps the band's
type), `linear` over the Delaunay triangulation of the valid pixels, or `cubic` (Clough-Tocher).
`linear` and `cubic` write Float64 and leave nodata outside the convex hull of the valid pixels
(pixels without a nodata value to write stay unchanged). When the valid pixels are all on a line,
they interpolate along it. Of equally near pixels, `nearest` takes the leftmost, then the uppermost.
NaN pixels count as valid unless a mask excludes them or, without a mask, NaN is the nodata
value, and spread to the pixels filled from them; `--nan-missing` fills them too. The output keeps
the band's nodata, description, unit, scale and offset: stored values are interpolated. With
`nearest`, it also keeps the band's color table and categories.

Distances are in the raster's coordinates, so non-square pixels are taken into account. Rotated
rasters are supported, sheared ones and complex bands are not. The mask, the output and its options
are those of [`fill-nodata`](#fill-nodata), which follows GDAL and
combines the closest pixel of each quadrant.

## sieve

```sh
terrio sieve INPUT OUTPUT [--st N] [-4|-8] [--nomask | --mask RASTER]
```

Areas of connected pixels with the same value smaller than `--st` pixels (2 by default) take the
value of their largest neighbour. The band's nodata pixels are left out unless `--nomask`.

## neighbors


```sh
terrio neighbors INPUT OUTPUT --kernel KERNEL [--kernel ...] [--method METHOD ...] [--size N]
                 [-b BAND] [--ot TYPE] [--nodata VALUE|none] [output options]
terrio neighbors dem.tif max5.tif --kernel equal --size 5 --method max
terrio neighbors image.tif edges.tif --kernel gaussian --kernel edge2 -b 2 --ot Float32
```

Focal statistics, as GDAL 3.12's `gdal raster neighbors`. Kernels: `u` and `v` (horizontal
and vertical derivatives), `edge1`, `edge2`, `sharpen`, `gaussian` (3x3 or 5x5),
`unsharp-masking` (5x5), `equal` (any odd size from 3 to 99), or a matrix written row by row,
`[[0,1,0],[1,1,1],[0,1,0]]`. Explicit matrices accept any positive odd square size,
as GDAL 3.13.3 does; the 99 limit applies to `--size`, not matrix dimensions. Filtering
work grows with pixels times coefficients, and strip margins grow with the kernel radius.
`--method` combines the weighted neighbours: `sum`, `mean`, `min`,
`max`, `stddev`, `median` or `mode`; give one for every kernel or one per kernel. The default is
`sum` for kernels whose coefficients sum to zero (`u`, `v`, `edge1`, `edge2`, zero-sum
matrices) and `mean` otherwise. Each input band (or the `-b` band) gives one output band per
kernel. The output type defaults to Float64 and the output nodata to the input band's.

Values follow GDAL's `VRTKernelFilteredSource` exactly: inputs are read as Float32, nodata and
NaN neighbours (with a nodata value) and zero coefficients are skipped, finite nodata
centres keep the input nodata value, even when `--nodata` changes the output tag
or removes it with `none`. NaN nodata centres are interpolated, matching GDAL 3.13.3;
pixels past the raster's edges repeat the edge pixels, and results are Float32 values
converted to the output type. `mode` breaks ties for the first value to reach the highest count,
in row order. The input is read and GeoTIFF/COG outputs are written a strip of rows at a time,
with the kernel's margin rows. The real-data comparisons with GDAL are identical
(`scripts/compare_focal_with_gdal.py`). GDAL's GDALG/VRT pipeline output and `--append` are not
supported.

## proximity

```sh
terrio proximity INPUT OUTPUT [--values 1,2] [--distunits PIXEL|GEO] [--maxdist N] [options]
```

`--srcband`, `--nodata` (the value of pixels beyond `--maxdist`, 65535 by default),
`--use-input-nodata`, `--fixed-buf-val`, `--ot` (Float32 by default). Targets are the non-zero
pixels unless `--values` lists them. `--distunits GEO` computes georeferenced Euclidean distances
across both axes (including non-square and rotated pixels), rather than scaling by pixel width
alone as GDAL does.

## clean-collar and nearblack

```sh
terrio clean-collar INPUT [OUTPUT] [--update] [--color black|white|R,G,B ...] [--white]
                    [--color-threshold N] [--pixel-distance N] [--add-alpha | --add-mask]
                    [--algorithm floodfill|twopasses] [output options]
terrio clean-collar scene.tif clean.tif --add-alpha
terrio nearblack scene.tif clean.tif --nb 0 --near 10 --color 0,0,0 --color 255,255,255
terrio clean-collar --update scene.tif
```

Sets the noisy, nearly black (or white, or `--color`) collar of an image to exact black (or
white, with `--white`), as GDAL's `gdal raster clean-collar` and `nearblack` do. Pixels within
`--color-threshold` (`-near`, 15) of a color in every non-alpha band are collar pixels; the
search inwards goes past up to `--pixel-distance` (`-nb`, 2) non-collar pixels. `--add-alpha`
adds an alpha band (transparent in the collar) and `--add-mask` a per-dataset mask (GeoTIFF:
internal). `clean-collar` runs a flood fill from the edges by default and retains the input's
alpha/mask representation; requested or retained alpha/mask processing regenerates
opacity from the collar rather than intersecting it with the old alpha/mask. `nearblack` runs nearblack's two passes (top-down then bottom-up, each scanning
lines from both sides) by default and adds alpha or masks only when asked. Both algorithms are
ports of GDAL's, in GDAL's scan order, and agree pixel for pixel with GDAL on the real
Sentinel-2 and Landsat 7 comparisons. Output is a new Byte raster with the input's
georeferencing and no nodata value; values are read as Byte (rounded and clamped).

`--update` (or an output equal to the input) updates a local GeoTIFF in place: its bands and
type are kept, with `--add-alpha` its last alpha band is updated (it must have one), and an
existing mask is kept unless mask processing regenerates it from the collar. The result is written next to the input, then replaces it, so a failure
leaves the input as it was; remote files, other formats and read-only files are refused. The
file is rewritten by Terrio's writer: overviews are dropped, and compression and tiling are those
of the output options. GDAL 3.12's in-place flood fill of a raster with an alpha band writes stale
alpha values on every modified line (2,715,128 alpha values of the Landsat 7 case become 0);
Terrio's alpha band matches GDAL's output to a new file instead. Images are processed in memory
as Byte values (one byte per band and pixel); the flood fill visits lines out of order. New-file output holds an interleaved
working image and a planar output image at once (about two Byte output buffers,
plus input data and any mask); this keeps the GDAL scan order and contiguous scanlines.
In-place updates follow input symlinks and retain mode bits. Replacement detaches
hard links and does not preserve ownership, ACLs or extended attributes.

`nearblack --update` and `clean-collar --update` follow GDAL's Byte processing:
non-Byte samples across the image are rounded/clamped to 0–255 before being written
back to the original data type. Terrio emits a warning for these inputs.
For RGBA sources, `nearblack --color black` compares four bands unless `--add-alpha`
or `--add-mask` selects alpha/mask processing; `clean-collar` keeps existing alpha.
With mask processing on RGBA, new-file output drops the alpha band, while in-place
output retains it, matching GDAL 3.13.3.

## enhance

```sh
terrio enhance INPUT OUTPUT --equalize
terrio enhance INPUT --equalize --config lut.txt     # write the tables
terrio enhance INPUT OUTPUT --config lut.txt          # apply tables
terrio enhance INPUT OUTPUT --src-scale 0 4000 [--lut-bins 256] [--ot Byte]
```

Contrast enhancement by lookup tables, as GDAL's `gdalenhance`. `--equalize` computes
histogram-equalization tables from each band's default histogram (`gdalinfo -hist`'s: stored
histograms and GDAL's approximate minimum and maximum included), without its first and last
buckets. Without an output, the tables are written to `--config` (or printed) in
`gdalenhance`'s format: a line per band, `1:Band -0.5:ScaleMin 255.5:ScaleMax` and the 256
entries. Without `--equalize`, `--config` reads such a file. A pixel's bin is
`(value - ScaleMin) * bins / (ScaleMax - ScaleMin)`, truncated and clamped; nodata pixels keep
their value after conversion to the output type. NaN nodata uses the first LUT bin, matching GDAL 3.13.3. The output keeps the georeferencing, metadata, band descriptions and color
interpretations, and the nodata value of bands of the output type; it is read and written in
strips (equalization reads the bands whole for their histograms). Equalization, LUT files and
LUT input are identical to `gdalenhance` on the real comparisons. Terrio extensions:
`--src-scale MIN MAX` (a linear stretch over the bins, without tables; `gdalenhance` parses
`-src_scale` but ignores it), `--lut-bins` (256 in GDAL) and `--ot` other than Byte (`gdalenhance`
refuses it). Byte output casts LUT results modulo 256, matching GDAL (for example,
a table value of 300 becomes 44). Byte nodata also truncates and wraps through a signed
32-bit integer (for example, -9999 becomes 241); values outside that intermediate range
and infinities become zero. This defines the behavior observed in the GDAL 3.13.3
reference build; C++ out-of-range conversion can vary by build. Non-Byte outputs preserve
exact source nodata before output conversion, including Float64 precision.
Select a wider `--ot` to retain larger LUT values.
Unlike `gdalenhance`, Terrio does not save the histograms it computes in an
`.aux.xml` sidecar.

## pansharpen

```sh
terrio pansharpen pan.tif rgb.tif sharpened.tif
terrio pansharpen pan.tif red.tif green.tif blue.tif sharpened.tif --weight 0.6 --weight 0.3 --weight 0.1
terrio pansharpen pan.tif rgbnir.tif rgb.tif --band 1 --band 2 --band 3 --bitdepth 12 --nodata 0
```

GDAL-compatible weighted Brovey: `spectral * pan / sum(weight * spectral)` at the pan
resolution. `--pan-band` picks the panchromatic file's band (1). Inputs must have the same CRS (or all omit it) and north-up geotransforms. Spectral inputs may
be multiband files or `PATH,band=N`; `--band` selects/reorders outputs in their flattened
input order. Every spectral input contributes intensity, including unselected output bands.
Weights default to equal weights and are used as provided, without normalization.

`--resampling` selects nearest, bilinear, cubic (default), cubicspline, lanczos or average.
Direct reads resample in the spectral native type; temporary upsampling first converts
spectral samples to the pan working type. Brovey works in the pan type for Byte/UInt16 and
Float64 otherwise. Intermediate integer results are rounded/clipped even with `--ot Float64`.
`--bitdepth` clamps Byte/UInt16 pan samples/results to `2^N-1`; other pan types ignore it,
as in GDAL. NBITS metadata is not inferred.

`--spat-adjust union` (default) pads unequal footprints with zero at their native resolutions,
`intersection` crops them, and `none` preserves the pan footprint. Extents align to the pan
pixel grid with GDAL's one-spectral-pixel tolerance. `--nodata VALUE` sets common nodata for
resampling and sharpening; `none` disables common nodata processing. By default GDAL 3.12's common value is inferred
from the selected pan band; spectral declarations do not override it. When common nodata
processing is disabled, GDAL's temporary upsampling buffer treats numeric source nodata as
ordinary sample values, and Terrio follows that behavior. Like GDAL, footprint padding/cropping drops the
source nodata declaration; use an explicit `--nodata` to preserve common nodata processing
with adjusted extents. A nodata contributor or zero weighted intensity
produces nodata in every output band when enabled; otherwise zero intensity produces zero.
Path and virtual reads follow GDAL's mask behavior: direct resampling honors explicit
dataset masks; temporary upsampling buffers, footprint-adjustment VRTs and common-nodata
override wrappers drop those masks. Nearest sampling copies pixels without applying masks.
Zero padding and nodata are separate: use `--nodata 0`
when padded margins should be missing. An output ending in `.vrt` (or `-f VRT`) writes a GDAL-compatible
`VRTPansharpenedDataset`, opening only source headers. Sources are stored as absolute paths
or URLs; moving the inputs requires updating those references. Declared VRT block sizes
must be positive integers and are treated as hints: Terrio uses fixed 512×512 internal
processing blocks. Opening the description and reading a window fetches the matching pan pixels and
spectral pixels with interpolation margins. GeoTIFF/COG outputs stream row strips with
bounded interpolation buffers; other output formats may gather the output in memory.
Inputs remain separate files needed by the VRT. Source formats without a lazy window
reader may load their pixels at open. As in GDAL, nodata metadata retains the supplied
number even when the working sentinel is rounded/clamped to an integer type. Rotated grids, cross-CRS alignment and
mixed output data types within a VRT are unsupported.
The command is also an MCP tool.

## dem

```sh
terrio dem MODE INPUT [COLOR_FILE] OUTPUT [options]
```

`MODE` is `hillshade`, `slope`, `aspect`, `color-relief` (which takes a color file), `TRI`, `TPI`
or `roughness`. Options: `-b`, `--compute-edges`, `--alg Horn|ZevenbergenThorne` (hillshade,
slope, aspect) or `--alg Riley|Wilson` (TRI); for hillshade `-z`/`--z-factor`, `-s` (`111120` for a geographic
DEM in metres), `--xscale`/`--yscale`, `--az`, `--alt`, `--combined`, `--multidirectional`,
`--igor`; `-p`/`--percent` (slope in percent); `--trigonometric`, `--zero-for-flat` (aspect); `--alpha`,
`--exact-color-entry`, `--nearest-color-entry` (color relief). Without `-s`, geographic DEMs are
scaled from the ellipsoid at their centre latitude, as `gdaldem` does since GDAL 3.11. Color files
are GDAL's: `value R G B [A]` or `value colorname [A]`, where the value may be `nv` (the nodata
value) or a percentage of the band's range; GMT `.cpt` files work too.

The DEM is read and the output written a strip of rows at a time, so neither is held whole
(for a GeoTIFF or COG output; other formats gather the output). `--max-memory MIB` sets about
how much memory the strips in flight may take, and so their height, like `gdalwarp -wm`; by
default, strips hold about 64 MiB of input values (for a Float32 DEM, about 300 to 550 MiB in
flight). The values do not depend on it. Below one row of the input's blocks, each strip decodes
the blocks it touches again: slower, with the same values. Percentages in a color file are of the band's range from
the `.aux.xml` statistics when there are some, otherwise from a first pass over the band, a strip
at a time within the same budget (so the DEM is read twice). An output that is also the input is
read whole first. `--max-memory` is refused where it cannot apply: for a VRT output and for an
output that is also the input.

`--kernel-version 3.12|3.13` selects terrain arithmetic (default `3.12`). The
`3.13` profile supports slope and standard hillshade, including both gradient
algorithms. Other products and hillshade variants require `3.12`. Use the version
matching the GDAL reference; transcendental and SIMD rounding can vary by platform.

A color relief written as a VRT (`-f VRT`, `--of VRT`, or a `.vrt` output) is a virtual raster of
lookup tables over the DEM, as `gdaldem color-relief -of VRT` writes it: three Byte bands (four
with `--alpha`), each a `ComplexSource` of the DEM's band with a `LUT` built from the color file
(the midpoints between entries with `--nearest-color-entry`, zero around them with
`--exact-color-entry`). The lookup tables are those `gdaldem` writes, so GDAL reads the same
pixels from both, and terrio reads such VRTs (`gdaldem`'s too) as GDAL reads them.

## viewshed

```sh
terrio viewshed dem_utm.tif visible.tif --ox 500000 --oy 4400000 --oz 2 --tz 0 --md 5000
terrio viewshed dem_utm.tif height.tif --ox 500000 --oy 4400000 --om GROUND --cc 0
terrio viewshed dem_utm.tif cumulative.tif --om ACCUM --os 10
```

Single-observer viewshed using GDAL's default edge recurrence. `--om NORMAL` produces Byte
visibility (255 visible, 0 hidden); `DEM` produces the minimum visible elevation and `GROUND`
the minimum visible height above the DEM surface, both Float64. Height modes ignore `--tz`.
`--md` is maximum distance, zero for unlimited, and crops the output rectangle. Its corner
pixels outside the radius receive `--ov` (default 0). `--band` selects a source band.

The DEM must be north-up in a projected CRS. Heights use DEM units and maximum distance
uses projected CRS units. Observer coordinates are converted to pixels by truncating toward
zero, as in GDAL. Outside observers start at an unobstructed nearest edge. Their height is
absolute when X is outside; when only Y is outside, GDAL samples elevation on the nearest row.
For physically consistent curvature, use horizontal and vertical units in metres: GDAL's
curvature formula uses the ellipsoid diameter in metres even for other projected units. `--cc` is the curvature
coefficient, equal to 1 minus the atmospheric refraction coefficient: 0 gives a flat Earth,
1 disables refraction. The default is 0.85714 for Earth ellipsoids, 1 for other bodies.

Like GDAL, numeric nodata values are treated as elevations and masks are ignored; this can
produce misleading occlusion. Nonfinite elevations in the processed rectangle produce an
error. Fill or crop missing elevations before use. Output has no nodata marker. The command
is also an MCP tool.

`--om ACCUM` places observers at pixel (0, 0), then every `--os` pixels along both
axes (default 10; must be positive). Observer coordinates are ignored and may be omitted.
The output covers the complete DEM; `--md` must be zero, as GDAL disallows a
maximum distance in cumulative mode. Each visible pixel contributes 1 and each hidden
pixel 0. The sums
are normalized to Byte with `floor((255 / maximum_sum) * sum)`, matching GDAL 3.13.3.
Binary64 rounding can map the maximum to 254 (for example, when the maximum count
is 25); the formula is retained for reference agreement.
Observer and target heights apply to every observer. Curvature is disabled in ACCUM,
including when `--cc` is supplied: GDAL 3.13.3 computes cumulative viewsheds in
temporary rasters without a CRS, so its curvature adjustment is zero. Terrio matches
that behavior; single-observer modes still apply curvature. Terrio honors `--band`;
GDAL 3.13.3 cumulative mode always reads band 1. Execution is sequential and uses
O(pixels) working memory; runtime grows with observers × pixels. Use wider spacing
or crop the DEM for large inputs. Counter overflow is rejected before computation.

Terrio applies the radius mask deterministically. GDAL 3.12 can race its left/right row jobs
for an outside observer, occasionally leaving an out-of-range boundary pixel visible. The
conformance suite checks Terrio's mask independently and compares in-radius GDAL pixels for
that case; all other viewshed cases compare every pixel.

## vpc

`vpc build` indexes point cloud tiles in a [virtual point cloud](https://github.com/PDAL/wrench/blob/main/vpc-spec.md)
(`.vpc`), as `pdal_wrench build_vpc` does: a STAC ItemCollection with each tile's footprint, point
count, dimensions, CRS and link. PDAL (`readers.stac`) and QGIS read it. Inputs are LAS, LAZ or COPC
files, EPT datasets, folders of LAS and LAZ files (not their subfolders) or `@FILE` lists. Only headers
are read, but a remote LAS or LAZ file that is not COPC is downloaded whole. Every tile must have the
same CRS. Statistics and overviews are not written.

`info`, `convert` and `filter` read a `.vpc` as one point cloud. A tile is opened only as its points are
read, and only if it meets `--bounds`; when none does, `convert` and `filter` may open the first one for
its dimensions. The tiles must share a CRS and dimensions; `vpc build` checks only the CRS.

```sh
terrio vpc build tiles/ -o tiles.vpc
terrio vpc build a.copc.laz https://host/b.copc.laz -o two.vpc
terrio convert tiles.vpc area.laz --bounds 500000 4000000 500100 4000100
```

## contour

```sh
terrio contour dem.tif contours.gpkg --interval 10
terrio contour dem.tif contours.gpkg --levels 100,150,200 --3d
terrio contour dem.tif contours.gpkg --interval 20 --offset 5 --levels 64.5
terrio contour dem.tif bands.gpkg --polygons --interval 10 --amin low --amax high
terrio contour dem.tif bands.gpkg -p --levels min,250,500,max
terrio contour dem.tif contours.gpkg -e 10
```

`contour` (alias `contours`) extracts line strings with `ID` and `ELEV` attributes; `--field`/`-a`
renames `ELEV`. Supply a positive `--interval`/`-i`, an exponential `--exp-base`/`-e`, fixed
`--levels`, or fixed levels with one of the other two. Interval levels are
`offset + k * interval`; exponential levels are `1, base, base^2, ...` for a base greater than 1
(`--offset` does not apply). Explicit levels are sorted and deduplicated; a first `min` and a last
`max` stand for the raster's minimum and maximum. The elevation field must be nonempty and
different from `ID`. `--band`/`-b` selects a band from 1 (default 1). `--3d` puts the elevation in
every vertex's Z coordinate.

`--polygons`/`-p` writes, as `gdal_contour -p`, one multipolygon per band between consecutive
levels, in ascending order, with `ID`, `ELEV_MIN` and `ELEV_MAX` attributes; `--min-field`/`--amin`
and `--max-field`/`--amax` rename the last two (`--field` does not apply). Interval and exponential
levels add bands bounded by the raster's minimum and maximum. Fixed levels alone bound bands on
both sides: values below the first or above the last level are not written, and a single fixed
level writes nothing. A value equal to a level belongs to the band above it, so the raster's
maximum pixels leave small holes in the top band, and a band's lower level is the upper level of
the previous band that has a ring, as in GDAL. With `--3d` every vertex carries the band's upper
level. Rings, their vertex order and orientation, holes and part order match GDAL 3.13.2; ring
orientation is not normalized and rings can touch or be degenerate where GDAL's are.

Interpolation follows GDAL's marching squares, including its exact-level perturbation, fixed saddle
connectivity and nodata-boundary subdivision. Boundaries extend from pixel centres to pixel edges.
The source CRS and full affine geotransform are retained. Lines are written in GDAL's order,
direction and vertex order: each once no later row can extend it. Declared nodata values and
non-finite pixels are excluded. `--nodata VALUE` overrides the nodata value; `--ignore-nodata`
includes declared nodata as data. These two options cannot be combined. Non-finite pixels are
always excluded.

Levels derive from the raster's range as GDAL reads it: the band's `STATISTICS_MINIMUM` and
`STATISTICS_MAXIMUM` metadata when both are present, otherwise its finite values other than the
declared nodata, even with `--nodata` or `--ignore-nodata`. Nodata pixels included as data
outside that range produce no interval levels. Conversely, a `--nodata` sentinel the file does not
declare, such as `-9999` on a DEM without a nodata value, stays in the range: a small interval
over that range can exceed the level limit below and fail, as `gdal_contour -snodata` does.
Declaring the nodata value in the file, or a larger interval, avoids it.

The raster is read by window a strip of rows at a time (about 8 MiB of values, or a row of its
blocks when that is larger and at most 64 MiB), as `gdal_contour` reads scanlines, so a DEM larger
than memory can be contoured. Levels that depend on the range (an interval, an exponential base,
`min`/`max`, or polygons) take a first pass over the band unless `STATISTICS_*` metadata gives the
range; on a remote raster larger than the HTTP block cache, that pass fetches the band once more, as
GDAL does. Lines are finished as the rows are read and polygon rings are kept until the last row,
then nested, as in GDAL. Lines are written as they are finished, without holding the layer, for a
GeoPackage, FlatGeobuf, GeoJSON, GeoJSON text sequence, CSV, Shapefile or GeoParquet file, new or
replaced. Without `-p`, memory then does not grow with the number of lines, except that GeoPackage
and FlatGeobuf keep each line's bounds for the spatial index. A GeoParquet output holds at most
2^31 contours, and a Shapefile 4 GB. Other formats, `--append`, `--overwrite`, and an existing
Shapefile or hard-linked file are written once the whole layer is in memory. A run that fails
leaves an existing output as it was. An input the window reader refuses (a TIFF it cannot read by
window, or with the GDAL backend a `GDAL:` path or a format only GDAL reads) is decoded whole, as
`open_raster` does, so it must fit in memory, and a VRT of resampled sources is read whole as
`translate` reads it. At most 100,000 levels are allowed. Complex bands and geolocation arrays are
unsupported. Standard vector output options apply.

## footprint

```sh
terrio footprint image.tif footprint.gpkg
terrio footprint image.tif footprint.gpkg --band 1,2 --intersection
terrio footprint image.tif footprint.gpkg --mask valid.tif
terrio footprint image.tif footprint.shp --singlepart --attribute survey=2026 --attribute "label=North block"
```

Writes one multipolygon of all finite, non-nodata pixels, preserving holes, disconnected areas,
the full affine geotransform (including rotated/south-up grids) and the source CRS. Boundaries
follow exact pixel edges, without overviews or simplification. Pixels connect through their sides
(4-connectedness); regions touching only at a corner stay separate polygon members, as in GDAL's
default footprint. An entirely invalid raster
produces an empty layer. By default, any band may be valid; `--intersection` requires all selected
bands to be valid. `--band` selects bands from 1; omitted, it uses all bands.

The output includes a text `location` field containing the input path. Local paths are stored exactly as supplied;
URL sources (inputs containing `://`, including GDAL virtual-path prefixes) omit
user information, query strings and fragments.
Use `--location-field NAME` to rename it or `--no-location` to omit it. Repeated
`--attribute NAME=VALUE` options add text fields to every feature; values may be empty or
contain `=`. Field names must be nonempty, have no surrounding whitespace, and be unique
ignoring case, including the location field. Output format limits still apply (Shapefile field names are limited to 10 characters
and text values are truncated to at most 254 bytes, at a UTF-8 boundary); use
GeoPackage to retain long names or values.

`--singlepart` writes one polygon feature per disconnected region, keeping holes, CRS and
all attributes on each feature. Without it, the output remains a single multipolygon.

`--mask` further restricts the footprint to finite, nonzero, non-nodata pixels of the mask's first
band; its grid and CRS must match the input. Alpha bands and external mask files are not used as
implicit masks. Complex bands and geolocation arrays are unsupported.

## polygonize

```sh
terrio polygonize INPUT OUTPUT [options]
```

`-b`, `--field NAME` (default `DN`), `--nln`, `--8` (8-connectedness), `--nomask`, `--mask RASTER`,
`-f`, `--append`, `--overwrite`. Polygons have holes; exteriors are counter-clockwise and holes
clockwise.

## as-features

```sh
terrio as-features dem.tif pixels.gpkg --geometry-type polygon --include-xy --include-row-col
terrio as-features landsat.tif pixels.csv --skip-nodata -b 3 -b 2
```

As `gdal raster as-features`: one feature per pixel, row by row, in a layer named `pixels`
(`--output-layer`). Fields: `CENTER_X` and `CENTER_Y` (pixel centres, `--include-xy`), `ROW`
and `COL` (`--include-row-col`), then `BAND_<n>` (Float) per band. `--geometry-type` is `none`
(an attribute table, the default), `point` (pixel centres) or `polygon` (pixel squares, in the
raster's CRS). `--skip-nodata` leaves out the pixels whose first reported band has its nodata
value after conversion to the source type; nearby Float32 values remain valid. Repeated band
selections are reported once, in their first-selected order. `-b` selects bands (GDAL 3.13.3 accepts `-b` but reports every band). `--append`
and `--overwrite` update an existing output, as for `polygonize`. The features are built in
memory; an estimated expansion above 512 MiB is refused before generating features.
Crop large inputs first. GDAL's `--update`, `--overwrite-layer` and
layer creation options are not supported.

## xyz

```sh
terrio xyz dem.tif dem.xyz
terrio xyz landsat.tif --allbands --csv --skipnodata > landsat.csv
terrio xyz dem.tif --srcwin 100 200 50 50 --skip 2 --dstnodata -9999
```

Writes a line per pixel with the X and Y of its centre and the band values, as `gdal2xyz.py`:
coordinates as `%.10g` when the raster's origin and extent are within 180 units, `%.3f`
otherwise, values as `%d` when the first band is Int32 or UInt32, else `%g`, converted to the
first band's type. `-b` (band 1 by default; repeat or comma-separate), `--allbands`,
`--skip N` or `--skip X,Y`, `--srcwin XOFF YOFF XSIZE YSIZE`, `--skipnodata`,
`--srcnodata` and `--dstnodata` (one value, or one per band), `--csv` and `--delimiter`. Output
goes to the file given, or standard output. The raster is read and the text written a strip of
rows at a time.

Compared with GDAL 3.13.3's `gdal2xyz.py` in the `raster-query` conformance suite: 11 of 11
text cases are byte-identical; an additional mixed-type non-finite integer nodata case
is rejected by both tools before sample data is written. Difference: `--skipnodata` and `--dstnodata` match NaN nodata values,
which `gdal2xyz.py` never matches (so it keeps those lines). `gdal2xyz.py`'s `-skip` takes no
value on its 3.12 command line; Terrio's `--skip N` is its function's `skip`. Not supported:
returning NumPy arrays (use `Raster.read`).

XYZ rejects non-finite source nodata when the first selected band's output type is integer,
as GDAL's NumPy conversion does.

## sample

```sh
terrio sample sites.gpkg samples.gpkg --raster dem.tif --raster rain.tif
terrio sample sites.gpkg samples.gpkg --raster image.tif --band 1,2,3 --prefix image
terrio sample sites.gpkg samples.gpkg --raster dem.tif --raster rain.tif \
  --t-srs EPSG:3857 --decimal-places 2
```

`sample` (alias `point-sample`) is the multi-raster point sampling tool. It samples the pixel
containing each point, adding a Float field for each raster/band pair. Repeat
`--raster` for multiple rasters; `--band` selects the same bands (from 1, default 1) from each.
Fields are named `FILE_STEM_bN`, or `PREFIX_bN` when one `--prefix` is supplied per raster in the
same order. Name collisions get `_2`, `_3`, etc.; existing attributes remain intact.

Each raster may have a different resolution, affine grid or CRS. Coordinates are transformed
for sampling while the output retains the original point geometries, Z/M, attributes and
CRS by default. `--t-srs CRS` reprojects the output points after sampling; it requires a declared
input CRS. Output reprojection failure is an error. `--decimal-places N` rounds newly sampled
values to 0–15 decimal places, with halfway values rounded away from zero. Existing attributes
are unchanged. Values remain numeric floats; output formats control trailing-zero display.
Rounding uses binary64 scaling, so decimal values very close to a halfway boundary may
fall on either side because of floating-point representation. Coordinates retain full precision.
Nodata, non-finite pixels, out-of-bounds locations and
null geometries yield null values.
Points that cannot be projected into a raster's CRS yield null samples for that raster too;
the CLI prints one warning per affected output field with the failure count. Errors constructing
the CRS transformation still fail the command.
Non-point geometries are rejected; use `singlepart` for multipart points first. Missing CRSs
are accepted only when both the points and the raster lack a CRS, using coordinates directly.
Complex bands and geolocation arrays are unsupported. Rasters are read lazily by block when
supported (whole-file formats and resampled VRTs are materialized), and
sample values are represented as 64-bit floats (integers above 2⁵³ may lose precision).

## zonal-stats

```sh
terrio zonal-stats counties.gpkg stats.gpkg --raster elevation.tif --raster rain.tif
terrio zonal-stats counties.gpkg stats.gpkg --raster image.tif --band 1,2 --prefix image \
  --stats count,min,max,mean,sum,stddev,median --all-touched
terrio zonal-stats counties.gpkg stats.gpkg --raster dem.tif \
  --t-srs EPSG:3857 --decimal-places 2
terrio zonal-stats zones.gpkg stats.fgb --inputs s2.csv \
  --stats count,mean,stddev,quantile_25,median,quantile_75,mode
```

`s2.csv` labels each input with a date and band, as Sentinel-2 assets (one single-band COG per
band and date) need:

```text
path,time,label
s3://bucket/S2A_20240701/B04.tif,2024-07-01,B04
s3://bucket/S2A_20240701/B08.tif,2024-07-01,B08
s3://bucket/S2B_20240711/B04.tif,2024-07-11,B04
```

An output ending in `.zarr` (or `-f Zarr`) gets the statistics as a cube instead of a layer:
a Zarr v3 store with one variable, named after the store (`ndvi.zarr` holds `ndvi`), of dims
`(geometry, time, band, statistic)`:

```sh
terrio zonal-stats zones.gpkg ndvi.zarr --inputs s2.csv --stats mean,median
```

- `time` is present when the `--inputs` rows have times (then every row needs one), as CF times
  when they are ISO 8601 dates; `band` when rows have labels or there are several bands. A date
  without one of the bands holds NaN for it; two rows on the same time and label are an error.
- The zones are stored as CF-1.8 polygon geometries with a CF grid mapping of their CRS, their
  fields and FIDs (`feature_id`) as coordinates along `geometry`: xarray opens the store, and
  [`.terrio.decode_geometry()`](xarray.md#save-and-open-a-cube) gives the geometries back. A zone
  without a polygon geometry is an error, as CF cannot store it.
- `--weights` gives the weighted statistics of every cell, as in a layer.
- `--t-srs`, `--decimal-places`, `--nln`, `--append` and `--overwrite` do not apply, and the zones
  input must have one layer.

`zonal-stats` (alias `zonal`) adds statistics independently for each polygon or multipolygon.
Repeat `--raster` for multiple rasters (or give `--raster @FILE`, a list of paths one per line)
and use `--band` for comma-separated bands from each: every band by default, as `gdal raster
zonal-stats` takes them. `--inputs FILE` reads a CSV table with a
header: `path` (required), and optional `time`, `label` and `band` (a band number; by default
each `--band`, or every band without `--band`); quote fields that contain commas (RFC 4180 quoting; a row with more fields than
the header is an error). Table rows naming the same path (as written) share one source, which a
`--raster` of that path also joins; a `--raster` given twice is two sources. A source is read
again for each band group (see the memory notes below). Over MCP, `--inputs` tables and `@FILE`
lists are refused: pass each raster as a `--raster` argument (labelled rows are not available
there).
Default statistics are `count,min,max,mean,sum,stddev`. Also available: `variance`, `cv`
(standard deviation over mean, null when the mean is 0), `median`, `quantile_P` for a
percentage P from 0 to 100 (`quantile_25`, `quantile_2.5`), `mode` (alias `majority`: the value
covering most of the zone, ties to the larger value), `minority` (ties to the smaller value),
`variety` (the number of distinct values), `valid_fraction` (the share of the zone that its valid
pixels cover, from 0 to 1: see below) and `frac_V` (the share of the zone's valid pixels,
or of their coverage with `--fractional`, equal to the value V: `frac_41` for a land-cover
class, 0 when V is absent, as exactextract's `frac`; V is compared exactly, so a Float32
raster's non-integer value must be given as its Float32 value). Quantiles interpolate linearly between the
closest ranks, as numpy's default, so `quantile_50` equals `median`. Standard deviation and
variance use the population definition. Fields are `FILE_STEM_bN_STATISTIC`,
`PREFIX_bN_STATISTIC` when one `--prefix` is supplied per raster, or `TIME_LABEL_STATISTIC`
for labelled `--inputs` rows (characters other than letters, digits and `_` become `_`:
`2024_07_01_B04_mean`); a labelled row without `band` that takes several bands names each
`TIME_LABEL_bN_STATISTIC`. Name collisions get `_2`, `_3`, etc. `count` and `variety` are
integers; the other statistics use 64-bit floats. GeoPackage tables hold at most 2000 columns:
a request that would exceed it fails before any pixel is read (without `--band`, the rasters'
headers are, for their numbers of bands); write FlatGeobuf or Parquet for more.

By default, a pixel contributes when its centre lies in the zone, following GDAL's rasterization
boundary rules. `--all-touched` includes every touched pixel. Holes are excluded. Overlapping
zones are evaluated independently, so a pixel can contribute to multiple zones. Declared nodata
and non-finite values are excluded; alpha bands and external masks are not applied implicitly.
With no valid contributing pixels, including null/empty geometries and zones outside the raster,
`count`, `variety` and `valid_fraction` are 0 and every other statistic is null. Source geometry, Z/M, attributes and CRS remain
unchanged by default. All non-null geometries must be polygons or multipolygons.

`valid_fraction` tells how much of a zone the other statistics saw: the share of its pixels (of
their coverage with `--fractional`) that are valid. The part of a zone outside the raster is missing
from it too: across the raster's edge, that share is multiplied by the share of the zone's area that
is on the raster. A zone half covered by clouds, or cut in half by the edge, gets 0.5, and 1 means
that the whole zone is on the raster and every pixel valid.

`--t-srs CRS` reprojects output zones after statistics are computed, so it does not change
pixel membership or the analytical grid. The input must declare a CRS, and output reprojection
failure is an error. `--decimal-places N` rounds only newly calculated floating statistics to
0–15 decimal places (halfway values away from zero); integer counts and original attributes
are unchanged. This controls numeric values, not coordinate precision or trailing-zero display.
Rounding uses the same binary64 scaling as `sample`; decimal values near halfway boundaries
are subject to floating-point representation. For point inputs, use `sample`/`point-sample`, which accepts multiple rasters in one command.

Rasters may use different resolutions, CRSs, rotated grids or south-up grids. Boundaries are
transformed for each raster; a boundary transformation failure is an error. Missing CRSs are
accepted only when both the zones and the raster have no CRS. Reprojection transforms stored
vertices without densifying curved edges. Zones are computed once per distinct grid (size,
geotransform and CRS) and shared by every raster on it, so many dates of one Sentinel-2 tile
cost one zone computation per resolution. Rasters are read lazily, local or remote, in strips of
block rows (about 8 MB of values), only the strips that zones cover, each over the columns from
its leftmost to its rightmost zone pixel; rasters are
processed in parallel (`RAYON_NUM_THREADS` sets the number of threads). Memory follows the
strip size and the number of threads, not the raster size: each raster being reduced holds up
to five strips of about 8 MB of its bands, or of a whole row of blocks when that is larger (a
row of 1024-row blocks of ten UInt16 bands 10,980 columns wide is 225 MB), and one raster is
reduced per thread. Median, quantiles, mode, minority, variety and `frac_V` also keep each zone's values
from the strip of its first row to that of its last: 8 bytes per pixel and band (16 with
`--fractional`), and while a zone finishes, one band's values binned by value (16 bytes per
distinct value, or per pixel with `--fractional`, plus 8 for the ranks of a binary median or
quantile). Of an 8- or 16-bit integer band, a zone of at least as many pixels as the type has
values (256 or 65,536) counts them in a histogram (2 or 512 KiB) instead, so all the bands of such a raster
are usually reduced at once. Results are the same, but with `--fractional`: such a zone sums its
coverages in another order, so their rounding can change its quantiles in the last digits, or which
of two values whose coverage sums tie within rounding is its mode or minority.
The rasters reduced at once keep at most 1 GiB of values together: a
raster's bands are reduced in groups that fit, one band at a time when one band's take more (a
zone covering a whole multi-band float raster), each group reading the raster again, and a group
waits while others hold the budget. The zones of each grid are held as
spans of covered pixels until every raster is reduced: 24 bytes per covered run of a row,
and per partially covered cell with `--fractional`. Building a zone takes a mask of its bounding
box for a moment, a byte per pixel (8 with `--fractional`). Integers above 2⁵³ can lose precision.
Complex bands and geolocation arrays are unsupported. Standard vector input/output options apply.

### Fractional coverage and weighting rasters

```sh
terrio zonal-stats zones.gpkg output.gpkg --raster dem.tif --fractional \
  --weights population.tif --weight-band 1 \
  --stats count,mean,sum,stddev,median,weighted_mean,weighted_sum,weighted_stddev
```

`--fractional` computes the polygon/cell intersection area in affine pixel coordinates:
coverage `c` ranges from 0 to 1, holes are subtracted, and boundary-only contact contributes
zero. It is incompatible with `--all-touched`. Count becomes a Real field equal to `sum(c)`;
sum is `sum(value*c)`, mean divides that sum by count, and population standard deviation
uses coverage weights. Min/max use any positive-coverage valid pixel. Median uses
exactextract's interpolated coverage-weighted histogram. Integer center/all-touched counts
and the existing unweighted defaults are retained.

`--weights` supplies a second raster for `weighted_mean`, `weighted_sum` and
`weighted_stddev` (`weighted_stdev` is an accepted alias). These statistics use weight
`c * weighting_value`; other statistics ignore the weighting raster. Without `--fractional`,
`c` is the existing binary center/all-touched membership. Select weighted statistics
explicitly in `--stats`. The weighting band defaults to 1. Every value raster must have
exactly the same dimensions, affine grid and equivalent CRS as the weighting raster;
align differing grids before analysis. Finite negative contributing weights are errors.
Zero weights contribute nothing. A nodata/nonfinite weight under a valid contributing
value makes that zone's weighted statistics null, without changing its unweighted statistics.
All-zero weights give weighted sum 0 and null weighted mean/standard deviation.

Values use each selected band's nodata in all modes, fixing the previous use of
band 1's nodata for every band; nonfinite values are excluded. Empty zones retain
count zero and null other statistics, including sums (exactextract/GDAL return zero sums
for empty zones). All statistics use binary64 arithmetic; overflow in weighted accumulation is an error. Explicit decimal rounding applies
to fractional counts as well as other new Real fields; integer counts and source attributes
are unchanged. Valid polygons/multipolygons are required for fractional overlay. Coverage is
planar in the raster grid, including rotated grids; geographic pixels are not weighted by
spherical area. Rasters are read in strips as above; dataset masks are not applied. Numeric
nodata remains available; use a nodata/NaN raster when mask-band validity must affect this
operation.


A weighting raster is opened and validated only when a weighted statistic is
requested; unweighted-only requests ignore it.

Fractional coverage masks use eight bytes per cell of the zone window, compared
with one byte for binary masks. On a complete 966×731 real NLCD window (706,146
pixels), three local count-only runs used peak RSS 44.2–44.7 MiB for binary and
49.6–50.6 MiB for fractional membership; median times were 0.068 and 0.080 s.
These measurements include process overhead and are not portable thresholds.
Requesting `median` additionally keeps each zone's values (8 bytes per zone pixel
and band, 16 with `--fractional`, as above), unless the zone is counted in a
histogram (a zone of an 8- or 16-bit integer band with at least as many pixels as
the type has values, see above).

## Vector datasets

These commands are GDAL 3.13's `gdal vector concat`, `partition`, `set-field-type`,
`make-point`, `create`, `export-schema`, `rename-layer`, `edit` and `update`. Their results are compared with GDAL in the
`vector-dataset` conformance suite (see [Testing](testing.md)).

### concat

```sh
terrio concat countries.gpkg us_counties.gpkg merged.gpkg                  # one layer per layer name
terrio concat a.shp b.shp c.shp all.gpkg --mode single --source-layer-field-name source
terrio concat *.gpkg stacked.gpkg --mode stack --output-layer "{DS_BASENAME}_{LAYER_NAME}"
terrio concat a.gpkg b.geojson out.gpkg --mode single --field-strategy intersection --dst-crs EPSG:3857
```

`--mode merge-per-layer-name` (the default) makes one output layer per distinct layer name,
`stack` one per input layer (named by the `--output-layer` template, `{AUTO_NAME}` by
default: `{DS_BASENAME}_{LAYER_NAME}`, or the layer name when both are the same), and
`single` one layer (`merged` by default). Templates also take `{DS_NAME}`, `{DS_INDEX}` and
`{LAYER_INDEX}` (from 0). Output layers are ordered by name, as GDAL orders them.
The generated source-layer field must have an unused name; collisions with source fields
are rejected before creating an output (GDAL's writer may instead rename a colliding field).
`--field-strategy union` (the default) keeps every field, matched by exact name;
`intersection` the fields every layer has, ignoring case. Fields of the same name merge into a
type holding both (reals over integers, 64-bit over 32-bit integers, strings otherwise).
Union fields such as `Name` and `name` remain distinct; formats requiring case-insensitive
unique column names may reject that schema (GDAL may rename columns when writing).
`--source-layer-field-name`/`--source-layer-field-content` add a first field naming each
feature's source (`source_ds_lyr` and `{AUTO_NAME}` by default). Each output layer has the
geometry type and CRS of its first source layer; features of layers in another CRS are
reprojected to it, or to `--dst-crs`. `-s/--src-crs` overrides the inputs' CRS. `-l` selects
input layers; `--append`/`--overwrite` update an existing GeoPackage as elsewhere. GDAL's
`--upsert`, `--skip-errors`, `--if`, `--oo`, `--co` and `--lco` are not supported.
Local inputs merged into one output layer are read and written a chunk of features at a time,
in the formats `convert` streams. Several output layers, `--append`, an output that is an input, and
`--overwrite` of a format with several layers hold the inputs and the output in memory.

Local GeoParquet files with the same columns (names, types and order), merged into one GeoParquet
layer, keep the type of each column, such as the lists of an embedding, `Float32`, small integers or
the time zone of a timestamp. With other columns in one of the files, a source-layer field,
`--append`, or an output that is an input, the columns are written from the features (see
[GeoParquet](formats.md)): a list becomes JSON text and `Float32` becomes `Float64`.

### partition

```sh
terrio partition counties.gpkg out --field STATE                         # out/counties/STATE=TN/part_0000000001.gpkg
terrio partition places.shp out --field country --field city --feature-limit 1000 -f GPKG
terrio partition places.shp flat --field featurecla --scheme flat --pattern "{FIELD_VALUE}_%03d" -f FlatGeobuf
terrio partition big.parquet out --max-file-size 500MB                     # parts of an estimated size
```

`--scheme hive` (the default) writes `layer/field=value/.../part_%010d.ext` directories, with
null values as `__HIVE_DEFAULT_PARTITION__`; `flat` writes the files in the output directory,
named `{LAYER_NAME}_{FIELD_VALUE}_%010d` (several values joined by `_`, nulls as `__NULL__`,
empty strings as `__EMPTY__`). `--pattern` sets the name, with `{LAYER_NAME}`, `{FIELD_VALUE}`
and one `%d`, `%5d` or `%05d` part number. Names and values are percent-encoded as GDAL encodes
them. Fields must be String or Integer fields; `OGR_GEOMETRY` partitions on the geometry type
(as GDAL 3.13 does). `--feature-limit` and `--max-file-size` split partitions into numbered
parts; the size estimate begins at 64 KiB plus the bytes each feature adds, and the minimum
size limit is 1 MiB. Without `--field`, they split the layer alone (GDAL 3.13). `--omit-partitioned-field` leaves the partitioning fields out
(automatic for Hive GeoParquet). The format defaults to the input's; files take GDAL's
extension of the format (`.json` for GeoJSON). An existing output is refused unless
`--overwrite` (only when it looks like a partitioned dataset) or `--append` (new parts are
numbered after the existing ones; GDAL also fills the last existing part while it is below the
limits) is given. GDAL's `--skip-errors`, `--co` and `--lco` are not supported, nor GDAL's
Parquet `_metadata` file.

Partition output directories carry a `.terrio-partition` ownership marker. Overwrite
validates options and every descendant entry before removal, refuses a directory containing
the path input, and requires a matching marker; unmarked directories must be removed
explicitly. Flat output accepts only the selected format's files and sidecars. Empty and
dot-only names are escaped. The Rust `partition_to_dir` API receives materialized layers,
so callers must keep any source files outside an overwrite target; path-based CLI/Python
calls check that relation. The command sorts the features by part
as it reads them, for the formats `convert` streams, and sets them aside in a temporary file (in
`TERRIO_TMPDIR`, else the system's temporary directory) beyond 4 MiB for one part or 16 MiB in
all; the output is only changed once the input is read. Other inputs are read into memory first.

### set-field-type

```sh
terrio set-field-type countries.gpkg out.gpkg --field-name POP_EST --dst-field-type Integer64
terrio set-field-type countries.gpkg out.gpkg --src-field-type Real --dst-field-type String
terrio set-field-type places.csv out.gpkg --field-name visited --dst-field-type Date --active-layer places
```

`--dst-field-type` (alias `--field-type`) is a type (`Integer`, `Integer64`, `Real`,
`String`, `Date`, `Time`, `DateTime`, `Binary`) or a subtype (`Boolean`, `Int16`, `Float32`,
`JSON`, `UUID`) implying its type; `--field-name` names the field, or `--src-field-type` changes
every field of a type. Values are converted as GDAL converts them: strings by their numeric
prefix (`"12abc"` is 12, `"abc"` 0, with warnings), reals truncated and clamped to 32 or 64
bits, 64-bit integers clamped to 32 bits, booleans from `true`/`yes`/`on`/numbers, dates and
date-times reformatted (dates become `YYYY/MM/DD` strings), text parsed as dates or times.
Features whose value cannot be converted (a date or blob to a number, a date to a blob) are left
out, with a warning, as in GDAL. Widths and precisions are kept. terrio's data model has no
separate Int16, Float32 or UUID storage: Int16 values are clamped to 16 bits in 64-bit
integers, Float32 values are doubles, UUIDs text, times text (`HH:MM:SS[.sss]`), and an
Integer field changed to Boolean holds 0 or 1 where GDAL keeps the integer. List types are not
supported.

A layer written to a new dataset is changed a chunk of features at a time, for the formats `convert`
streams. Several layers, and `--append` or `--overwrite`, are held in memory.

Numeric-prefix conversion of unusually long text values currently involves repeated parsing
and can be expensive.

### make-point

```sh
terrio make-point trace.csv points.gpkg --x longitude --y latitude --dst-crs EPSG:4326
terrio make-point stations.gpkg points.gpkg --x easting --y northing --z elevation -l stations
```

Replaces the geometries of the first layer (or `-l`) with points read from numeric or text
fields (text must hold a number, surrounding spaces allowed; null numbers are 0, as in GDAL),
keeping every field. `--z` and `--m` add Z and M. `--dst-crs` assigns a CRS without
reprojecting; without it the points have none, as in GDAL. Unlike GDAL, Integer64 fields are
accepted. GeoPackage and Shapefile writers, WKB exports and GeoArrow exports preserve M values; writers for
formats without measure support drop them (and Shapefile ZIP writing refuses M coordinates).

Text coordinates accept NaN and infinity as GDAL 3.13.3 does; use finite coordinates for
valid extents and spatial indexes. GDAL can report an extent-update error for infinite
GeoPackage coordinates even while its command exits successfully.

### create

```sh
terrio create sites.gpkg --output-layer sites --geometry-type POINT --crs EPSG:4326 \
  --field "name:STRING(80)" --field visits:INTEGER --field total:INTEGER64 --fid site_id
terrio create empty.gpkg --like countries.gpkg --layer countries --output-layer countries_new
terrio create copy.gpkg --schema countries.schema.json
terrio create sites.gpkg --update --output-layer more --geometry-type LINESTRING --crs EPSG:4326
```

Creates a dataset of empty layers from an `OGR_SCHEMA` document (`--schema`, a file or JSON
text, such as `terrio export-schema` writes), from the layers of a template dataset
(`--like`, `-l` choosing layers), or from `--geometry-type`, `--crs`, `--field
NAME:TYPE[(WIDTH[,PRECISION])]` and `--fid`. `--output-layer` names a single layer.
`--update` adds the layers to an existing GeoPackage (a layer of the same name is refused);
`--overwrite` replaces an existing dataset. `--fid` names the FID column of new GeoPackages.
Field types are mapped onto terrio's (see set-field-type); 32-bit `INTEGER(10)` fields keep no
width of 10 or more, which marks 64-bit integers. Z and M suffixes of geometry types are
accepted but not recorded in empty layers (a warning says so). Curve, surface, TIN and list
types, `--geometry-field` and GDAL's `--oo` are not supported.

Vector schema/template creation orders fields by name, matching GDAL 3.13; explicit
`--field` arguments keep their order.

### export-schema

```sh
terrio export-schema countries.gpkg
terrio export-schema natural_earth.gpkg --layer ne_50m_admin_0_countries -o countries.json
```

Prints the dataset's `OGR_SCHEMA` (GDAL's `ogr/data/ogr_fields_override.schema.json`), as
`gdal vector export-schema` does: per layer its name, `"schemaType": "Full"`, geometry fields
(name, camel-case type with `Z`/`M`, nullability, `coordinateSystem` as `{"authid":
"EPSG:4326"}`, or `{"wkt": ...}` without an authority code, `null` without a CRS), the FID
column and the fields (name, type, subtype, width, precision, nullability, unique constraint,
default). Local GeoPackages are described from their table declarations (exact column types,
`NOT NULL`, `UNIQUE` and defaults); other formats from the layers read (integer fields are
`Integer64` when 10 or more digits wide or holding 64-bit values, as GDAL's DBF reader and
GeoJSON reader type them).

### rename-layer

```sh
terrio rename-layer data.gpkg --input-layer roads --output-layer transport
terrio rename-layer source.gpkg renamed.gpkg --ascii --lower-case
```

Renames a chosen layer or normalizes every layer name. `--ascii`, `--lower-case`,
`--filename-compatible`, `--reserved-characters`, `--replacement-character` and
`--max-length` control normalization; colliding results receive unique suffixes.
A selected rename retains the other input layers; name collisions are rejected clearly.
GDAL's CLI `--input-layer` selection can instead produce only the selected layer.
Without an output, local GeoPackages are changed in place, including their indexes,
triggers and metadata references. Other formats require an output.

### edit

```sh
terrio edit data.gpkg --crs EPSG:4326 --metadata SOURCE=survey
terrio edit data.gpkg edited.gpkg --active-layer roads --geometry-type LINESTRING
```

Assigns CRS without reprojecting, changes declared geometry type (including Z/M), or
sets/removes dataset and layer metadata (`--metadata`, `--unset-metadata`, `--layer-metadata`,
`--unset-layer-metadata`, each repeatable). Metadata edits and Z/M declarations require
GeoPackage outputs; other output formats reject those options. `--active-layer` selects one
layer, matching exact names first and otherwise ignoring ASCII case. Default CRS and
geometry edits skip attribute-only tables. `--crs none` removes a CRS. `--unset-fid`
requires an output. Geometries are not converted by a declaration change. An output copy
retains default-domain GeoPackage metadata; named domains are not copied, matching GDAL 3.13.3.

In-place GeoPackage edits materialize the database and replace it with a unique temporary
file beside the resolved input. Mode bits and symlink targets are preserved; hard links
are detached, and ownership, ACLs and extended attributes are not preserved. Exclude
concurrent writers: journal/WAL checks are not transaction locks. Atomic replacement
is not a power-loss durability guarantee. Output creation and metadata application are
separate steps, so a failed output edit can leave a file.

### update

```sh
terrio update incoming.gpkg existing.gpkg --key code --mode merge
```

Matches features by FID, or by repeated `--key` fields of matching types. `--input-layer`
and `--output-layer` select layers. `merge` updates matched features and appends unmatched
ones; `update-only` and `append-only` restrict that behavior. NULL keys match nothing, so
merge and append-only append them, while update-only skips them. A key matching several
output features matches none. Shared fields and geometry are updated without reprojection;
output-only fields are retained and input-only fields are not added.

GeoPackages use the in-place mechanism above. Other formats stage new files then replace
the originals. Multi-file replacements are not atomic across sidecars and a failure may
leave a partial replacement. Successful Shapefile replacements remove obsolete QIX/SBN/SBX
indexes and optional PRJ/CPG sidecars not produced by the new write.

## sql

```sh
terrio sql countries.gpkg selected.gpkg --query \
  "SELECT ADMIN, POP_EST AS population FROM countries WHERE POP_EST > 10000000 ORDER BY POP_EST DESC LIMIT 10"
```

Runs the read-only [SQL subset](sql.md). `FROM` must name an input layer,
matched case-insensitively; `--layer` can restrict the available layers. Supports computed
columns, aliases, single-field `DISTINCT`, `COUNT`/`SUM`/`AVG`/`MIN`/`MAX`, and attribute
`LEFT JOIN` within the input dataset, plus `WHERE`, one primary `ORDER BY` field and `LIMIT`.
Grouped queries support attribute `GROUP BY` and ordering by a selected output column
or alias. The shared engine also supports the documented planar/EPSG spatial functions
in SELECT expressions and that SELECT's WHERE clause; standalone `--where` filters
remain attribute-only.

```sh
terrio sql countries.gpkg population.gpkg --query \
  "SELECT ADMIN, POP_EST/1000000.0 AS millions FROM countries"
terrio sql countries.gpkg summary.gpkg --query \
  "SELECT COUNT(*) AS countries, SUM(POP_EST) AS population FROM countries"
```

Computed columns and joins retain primary geometries, CRS and feature IDs. `DISTINCT` and
summaries produce attribute-only results. Output drivers apply their normal file-ID conventions.
String predicates (comparisons, `IN` and `BETWEEN`) now ignore ASCII case to match
current OGRSQL; `ORDER BY` and `MIN`/`MAX` retain case-sensitive ordering.
Output field names must be unique, ignoring case. The `convert --sql` path retains its legacy
single-layer fallback for `FROM` and allows duplicate output field names.

As GDAL's OGR SQL dialect does, a query keeps the layer's geometry without naming it
(`ogr2ogr -sql "SELECT a FROM t"` writes the geometry too). `--nlt` converts the result's
geometries as `ogr2ogr -sql ... -nlt` does, and `--nlt NONE` drops them. A GeoParquet file, on
disk or remote, is read with the columns the query names only (all with `*`), plus the geometry
column when the result holds the geometry or the query uses it. Joins, and WHERE clauses the
reader cannot evaluate (spatial functions), read the layer whole, as other formats are read, and
`--nlt NONE` then drops the geometry after reading it:

```sh
P=https://example.com/parcels.parquet
# Fetches the foglio, particella and tipo column chunks of the matching row groups only.
terrio sql "$P" out.csv --nlt NONE \
  --query "SELECT foglio, particella, tipo FROM parcels WHERE foglio = '0001'"
# The same with convert: --nlt NONE leaves the geometry column unread.
terrio convert "$P" out.csv --where "foglio = '0001'" --select foglio,particella,tipo --nlt NONE
```

In a streamed conversion (see [convert](#convert)), `convert --nlt NONE` leaves the geometry
unread unless `--spat`, `--explodecollections`, `--simplify` or `--segmentize` needs it first.
Conversions read whole (`--sql`, or outputs written whole such as XLSX) read the geometry, then
drop it.

## Geometry operations

```sh
terrio centroid countries.gpkg centroids.gpkg
terrio singlepart countries.gpkg parts.gpkg --layer countries
terrio vertices roads.gpkg nodes.gpkg
```

All three preserve the input attributes and CRS and stream batches of features when the input
and output formats allow it, as `convert` does. `MultiCurve` inputs to `singlepart`, as well as
`--append` and `--overwrite` of a GeoPackage, process whole layers. `centroid` (alias `centroids`) computes a 2D,
planar centroid: area-weighted for polygons with holes subtracted, length-weighted for lines,
and equally weighted for points. Collections use the highest non-degenerate dimension. Empty
and null geometries yield null centroids, retaining the feature. The calculation uses the input
coordinate units; reproject geographic data first when a centroid in linear units is needed.

`singlepart` (alias `multipart-to-singlepart`) recursively splits multipart geometries and
collections, retaining Z/M and assigning new sequential feature IDs from 1. Null geometries
and empty single geometries are retained; empty multipart geometries yield no features.

`vertices` (alias `extract-vertices`) retains Z/M and adds `source_fid` (text, preserving all
64-bit IDs), `part_index`, `ring_index` and `vertex_index`. Indices start at 0; polygon exteriors
are ring 0, while non-polygons have a null ring index. Parts follow recursive traversal order.
The repeated closing vertex of each polygon ring is included, including when the format reader
omits it internally. Null and empty geometries yield no vertices. Field name collisions are
resolved case-insensitively with `_2`, `_3`, etc.
Each output point receives a copy of the source feature's attributes; when streamed to disk,
batches of input features are expanded and written incrementally (all vertices of a single
source feature are still emitted in one batch).

Vector inputs accept repeated `--layer`/`-l`. These commands, `footprint` and `sample` accept
`-f FORMAT`, `--nln NAME` (one output layer), `--append` and `--overwrite`. As with `convert`,
the default writes a new dataset, replacing an existing file; `--overwrite` replaces only
the named layers of a GeoPackage, preserving its other layers.
Rust operations retain source feature IDs except when generating new features. Output formats
can assign new dataset-specific IDs when writing; GeoPackage outputs normally number them from 1.

## Vector topology

```sh
terrio buffer roads_utm.gpkg buffers.gpkg --distance 100 --quad-segs 30
terrio overlay parcels.gpkg zones.gpkg intersections.gpkg --operation intersection
terrio overlay parcels.gpkg zones.gpkg remainder.gpkg --operation difference
terrio dissolve counties.gpkg states.gpkg --field STATEFP
terrio is-valid polygons.gpkg validity.gpkg
terrio make-valid polygons.gpkg repaired.gpkg
terrio clean roads.gpkg cleaned.gpkg --snap-grid 0.01
```

These operations use planar XY coordinates in the source CRS. Buffer distances and cleanup
spacings are in metres for metre-based CRSs, and **degrees for geographic CRSs**; reproject
with `convert --t-srs` first when a linear distance is needed. They use pure Rust and require
no GDAL or GEOS installation. The per-feature commands (`buffer`, `is-valid`, `make-valid`,
`clean`) stream a chunk of features at a time when the input and output formats allow it, as
`convert` does; with `--append`, `--overwrite` of a GeoPackage, or an output that is the input, they read whole
layers, as `overlay` and `dissolve` always do. All accept the vector layer selection and output
options described above, including append and overwrite.

`buffer` retains attributes, source IDs and null geometries. Other outputs are XY
MultiPolygons with round caps and joins; `--quad-segs` controls segments per quadrant (1–4096,
default 30). Negative distances erode polygons; points and lines then have empty buffers.
Non-finite distances and invalid geometries fail; run `make-valid` first when needed.

`overlay` accepts Polygon/MultiPolygon features in a common CRS; both inputs may also have
unknown CRS. It does not reproject automatically. `--operation` is `intersection` (default),
`union`, `difference` or `symmetric-difference` (alias `xor`). `--layer` selects left layers;
`--overlay-layer` selects the single right layer when its dataset has several. Output fields
have `a_` and `b_` prefixes, followed by text `a_source_fid`/`b_source_fid` fields preserving
64-bit source IDs. Fields of an absent side are null. Collisions receive `_2`, `_3`, etc.
Null and empty geometries contribute no area; touching lines and points are omitted. Results
have sequential IDs from 1. Overlaps within an input retain source feature multiplicity;
dissolve the input first when disjoint coverage is required.

```sh
terrio layer-algebra intersection input.gpkg method.gpkg output.gpkg
```

`layer-algebra OPERATION input method output` supports `intersection`, `union`,
`sym-difference`, `identity`, `update`, `clip` and `erase` for valid polygon, line,
point, multipart and collection inputs in matching CRS. It constructs XY output;
Z/M ordinates are dropped. Overlapping polygon components in a collection are
queried as their union. Untouched single-part collections keep their outer type.
Inputs are materialized. `--layer` selects input
layers; `--method-layer` chooses one method layer. Existing output requires
explicit `--overwrite` or `--append`; failed preflight preserves output files.

Intersection, union, symmetric difference and identity include both attribute
schemas with default `input_` and `method_` prefixes. Clip, erase and update use
the input schema without a default prefix. `--input-prefix` and `--method-prefix`
override these defaults. Prefix collisions receive numeric suffixes. Update
copies method values whose original names match the output field names; adding
an input prefix can therefore leave method values null. Null input geometry is
skipped; update also retains typed-empty method geometry. IDs are sequential
from one, with source multiplicity retained. The general output geometry type is
inferred from results rather than preserving an unknown input declaration.

`--keep-lower-dimension-geometries true|false` defaults to true. When false,
intersection, identity and union omit a pair intersection whose dimension is
below the smaller input geometry dimension. A mixed collection is retained when
its maximum dimension qualifies. Clip always retains lower-dimensional results;
erase and update subtract full method geometry. Symmetric difference subtracts
both sides regardless of this option. Individual point cuts do not remove line
length; line/line crossings node the remaining linework.

Rust exposes `ops::layer_algebra::{layer_algebra, LayerAlgebraOperation,
LayerAlgebraOptions}`. Python `terrio.layer_algebra(src, method, operation, *,
layer=None, method_layer=None, keep_lower_dimension_geometries=True,
input_prefix=None, method_prefix=None)` returns a Layer. JavaScript
`layerAlgebra(src, method, operation, {layer, methodLayer,
keepLowerDimensionGeometries, inputPrefix, methodPrefix})` returns a Dataset.
Each binding requires one layer per input unless selected. CLI registration
supplies the MCP tool. Field selection, output type forcing and on-the-fly
reprojection are outside this operation's option subset; prepare inputs with
`convert` when needed.

`dissolve` also accepts only valid Polygon/MultiPolygon features. Without `--field` it merges
the whole layer; repeat or comma-separate `--field` (alias `--by`) to group by typed attribute
values. Null values form a group; non-finite numeric group values are rejected. Only grouping
fields and `feature_count` are retained. Null geometries count toward a group but add no area;
an all-null group stays null. Groups follow first-seen order with sequential IDs from 1;
an empty layer produces no features. Output topology is XY MultiPolygon.

`is-valid` (alias `validity`) appends collision-safe Boolean `is_valid` and text `valid_reason`
fields, preserving geometry, Z/M and attributes. Null geometry has null status/reason; empty
geometry is valid. Rings are logically closed even if their driver omits the repeated closing
vertex. Reasons describe the first detected problem; their wording differs from GEOS.
Non-finite XY coordinates are reported as invalid.

`make-valid` preserves already-valid geometry, including Z/M. Invalid polygons use an odd-even
triangulated fill, which can change Polygon to MultiPolygon; rebuilt topology is XY. Collapsed
area parts are dropped, rather than returned as lines or points; a fully collapsed polygon
becomes an empty MultiPolygon. Degenerate lines become empty lines, and collections are
repaired recursively. Attributes, null features and source IDs are retained. Non-finite XY
or an unsuccessful repair returns an error.

`clean` removes consecutive XY duplicates, closes rings, drops empty/collapsed parts and repairs
invalid polygons. `--snap-grid` is a finite nonnegative spacing in CRS units: 0 (default) disables
snapping, otherwise XY coordinates round to the nearest multiple, with ties away from zero.
The first retained duplicate supplies Z/M; polygon repair discards Z/M when it rebuilds topology.
A fully collapsed feature becomes null, retaining its attributes and source ID. Non-finite XY
and coordinate overflow fail. Output formats may assign their own feature IDs on writing.

## Vector geometry commands

```sh
terrio simplify counties.gpkg simple.gpkg --tolerance 500
terrio segmentize borders.gpkg dense.gpkg --max-length 0.1
terrio convex-hull parcels.gpkg hulls.gpkg
terrio concave-hull places_by_country.gpkg hulls.gpkg --ratio 0.3 --allow-holes
terrio swap-xy latlon.gpkg lonlat.gpkg
terrio set-geom-type roads.gpkg roads_multi.gpkg --multi --dim XYZ
terrio combine places.gpkg places_by_country.gpkg --group-by adm0_a3
terrio sort buildings.gpkg buildings_sorted.fgb --method hilbert
terrio convert counties.shp simple.gpkg --simplify 0.01
```

These are pure-Rust equivalents of GDAL 3.13's `gdal vector` commands of the same names; no
GDAL or GEOS installation is needed. Distances are in the input CRS units (degrees for
geographic CRSs). All accept the vector layer selection and output options described above.
The per-feature commands (`simplify`, `segmentize`, `convex-hull`, `concave-hull`, `swap-xy`,
`set-geom-type`) keep attributes, feature IDs and null geometries, and stream a chunk of
features at a time when the input and output formats allow it, as `convert` does; `combine` and
`sort` read whole layers, as GDAL does. The `vector-geom` conformance suite
(`scripts/compare_vector_geom_with_gdal.py`) compares them with GDAL and GEOS on real data.

`sort` from a GeoParquet file to another keeps the type of each attribute column, such as the lists of
an embedding, `Float32` or small integers; a dictionary (a pandas `category`) stays one, with 32-bit
keys instead of 8 or 16 bits. With `--append`, when the output is the input, or when the file has an
Arrow `Date64` column or an 8- or 16-bit dictionary inside a list or struct, the layer is written
from the features instead: lists stay lists, but small integers become `Int32` and `Float32` becomes
`Float64`.

`simplify --tolerance` ports JTS 1.20.0's `TopologyPreservingSimplifier`, with adaptations
checked against GDAL's GEOS-backed `OGRGeometry::SimplifyPreserveTopology`:
Douglas-Peucker simplification of every line and
ring, where a section is flattened only when the new segment crosses no other segment of the
feature and moves no other part (a hole, say) to its other side. Rings keep at least four
points and their start point may move. Simplification is per feature, so shared boundaries
between features may separate. Outputs are vertex-for-vertex identical to `gdal vector
simplify` on the conformance data. Z is kept and M dropped, as GDAL's GEOS conversion does.
`convert --simplify TOLERANCE` (`ogr2ogr -simplify`) applies the same operation before
reprojection and keeps a geometry whose simplification fails.

`simplify --method douglas-peucker` ports JTS 1.20.0's `DouglasPeuckerSimplifier` without its
repair step (OGR's `OGRGeometry::Simplify` and shapely's `simplify(..., preserve_topology=False)`
call GEOS's port of it): each line and ring on its own, a section flattened when no vertex is
farther than the tolerance from the new segment (a distance equal to the tolerance flattens it)
and otherwise split at its farthest vertex. Line endpoints stay; a ring may also lose its start
point. It is faster than `preserve-topology`, but a ring may cross itself or a hole cross its
shell at large tolerances, and invalid results are not rebuilt (JTS and GEOS rebuild them with a
zero-width buffer). A ring left with fewer than four points keeps its vertices with
`--collapse keep` (the default), so that no polygon or hole disappears; `--collapse drop` removes
it as JTS does, and a polygon whose shell collapses becomes empty. A multi geometry keeps its type
when one part is left (JTS and GEOS return the part). With `--collapse drop`, the vertices are
those of OGR's `Simplify` (GDAL 3.13.3, GEOS 3.14.1) for every feature whose result is valid in
both: all 95 Tennessee counties at 0.001 to 0.05 degrees and at 500 m and 5 km in EPSG:5070,
3,201 of 3,221 US counties at 0.01 degrees, 173 to 175 of 176 or 177 countries at 0.01 to 1
degree (the others are invalid), and all 78 Las Vegas roads.
Python's `terrio.simplify_wkb` and JavaScript's `simplifyWkb` run it on WKB directly, in parallel
over features, keeping each geometry's byte order, type code (ISO or EWKB, with SRID), Z and M.

`segmentize --max-length` is OGR's `segmentize`: a segment of length L gets
`floor(L / max - 0.01)` evenly spaced points (none when L is within a relative 1e-5 of the
maximum). Lines are processed from the end with the larger X (then Y), so a line and its
reverse get the same points, and added points copy the Z/M of the segment start in that
direction (they are not interpolated). Ring closing segments are divided too. `convert
--segmentize` is `ogr2ogr -segmentize`; it cannot be combined with `--simplify`.
Segmentization allows at most ten million output vertices per feature across its
lines, rings and collection members. It checks each component against the remaining
budget before allocating its output. This limit does not cap a whole layer's total output.

`convex-hull` ports JTS's Graham scan: a polygon starting at the lowest, then leftmost, vertex,
clockwise; a line string for collinear input and a point for one distinct vertex. The layer's
type becomes unknown. `concave-hull --ratio R` (0 most concave, 1 convex) ports JTS's
`ConcaveHull` for points and lines (erosion of the Delaunay triangulation of the vertices, by
longest border edge) and `ConcaveHullOfPolygons` for polygons (erosion of the constrained
Delaunay triangulation of the space between them, united with them); `--allow-holes` allows
holes and `--tight` makes polygon hulls follow the polygons' outer boundaries. The point and
constrained polygon triangulations also port JTS, retaining construction and traversal order
with compatibility adaptations tested against executable GEOS 3.14.1. Hull regressions include
co-circular grids and multipart polygons; tolerances and source revisions are recorded in
[the provenance record](jts-provenance.md). As GDAL 3.13, polygon
and multipolygon layers keep their declared type and hulls are forced to it, which can join
several polygons into one invalid polygon in a layer declared POLYGON; other layers' type
becomes unknown.

`set-geom-type` ports OGR's `forceTo` for linear and circular-arc curve geometries:
`--geometry-type TYPE` (`POINT`, `LINESTRING`, `POLYGON`, `MULTIPOINT`, `MULTILINESTRING`,
`MULTIPOLYGON`, `GEOMETRYCOLLECTION`, `CIRCULARSTRING`, `COMPOUNDCURVE`, `CURVEPOLYGON`,
`MULTICURVE`, `MULTISURFACE`, `CURVE`, `SURFACE` or `GEOMETRY`, with an optional `Z`, `M`, `ZM`
or `25D` suffix), or a combination of `--multi`/`--single`, `--linear`/`--curve` and
`--dim XY|XYZ|XYM|XYZM` (added Z and M values are 0). Conversions that cannot be made leave the
geometry type as it is (OGR may still apply the target's dimensions); `--skip` drops those
features. `--layer-only` changes only the declared layer type, `--feature-only` only the
geometries. With `--layer-only --geometry-type TYPE` or `--geometry-type GEOMETRY`, a
GeoPackage output declares that type; a feature that does not fit it is an error (GDAL writes
such a file with a warning, although the GeoPackage specification does not allow it). With
`--layer-only` and another option (`--multi`, `--dim`...), it declares the type its features
share. `--append` to an existing layer keeps that layer's declaration, and other formats
declare the type their features share. `--linear` approximates circular arcs at GDAL's default
4° step; `--curve` promotes linear lines and polygons to `COMPOUNDCURVE`, `CURVEPOLYGON`,
`MULTICURVE` or `MULTISURFACE`.
Polyhedral/TIN types (`TIN`, `TRIANGLE`, `POLYHEDRALSURFACE`) are refused. GeoPackage and
Shapefile writers, WKB exports and GeoArrow exports store M values (writers for formats without measure support drop
them, and Shapefile ZIP writing refuses M coordinates), and the declared Z/M of a layer follows
its geometries.

`combine` collects each group's geometries into one feature: without `--group-by` the whole
layer (an empty layer produces no features, as in GDAL), otherwise one feature per combination of the fields' values (repeat or comma-separate).
Groups are ordered by their values as OGR formats them as text, nulls as empty text, as GDAL
orders them. Output fields are the grouping fields; `--add-extra-fields sometimes-identical`
also copies the fields identical within at least one group (null for the groups where they
differ) and `always-identical` those identical within every group. Layers of single-part types
give MultiPoint, MultiLineString or MultiPolygon features, others GeometryCollections; parts of
multi-part inputs are added one by one unless `--keep-nested` adds them whole (the output then
becomes a GeometryCollection). A geometry that does not fit the layer's collection type is an
error, as in GDAL. Null and empty geometries add nothing (a group of them gets an empty
collection); when any geometry has Z, all outputs do (0 where missing). Feature IDs are
sequential from 1.

`sort --method hilbert` (default) orders features by GDAL's Hilbert code of the centre of each
bounding box on a 65535 × 65535 grid over the layer's extent; `--method strtree` by the leaf
order of JTS's sort-tile-recursive packing with nodes of 10 (slices by box centre X, each sorted
by box centre Y). Null and empty geometries go last. terrio's sorts are stable, GDAL's are not:
features whose keys tie may come in another order. Writing a sorted layer to FlatGeobuf
re-sorts it for the spatial index.

Not supported: GDAL's `--active-layer`, `--active-geometry` and `--geometry-field` (terrio
layers have one geometry), `--use-tempfile` for `sort`, and the `--skip-errors`, `--upsert`
and creation-option flags of `gdal vector` writes.

## Raster clipping

`terrio raster-clip` follows `gdal raster clip` (GDAL 3.13.3). It keeps the part of a
north-up raster inside a bounding box, a polygon/multipolygon (WKT or GeoJSON) or a
template dataset:

```sh
terrio raster-clip dem.tif clipped.tif --bbox 500055,4439720,500255,4439900
terrio raster-clip dem.tif clipped.tif --bbox=-105,40,-104.9,40.1 --bbox-crs EPSG:4326
terrio raster-clip dem.tif clipped.tif --geometry 'POLYGON ((...))' --geometry-crs EPSG:32613
terrio raster-clip dem.tif clipped.tif --like counties.gpkg --like-where "NAME = 'Davidson'" --add-alpha
```

Supply exactly one of `--bbox`, `--geometry` or `--like` (with `--like-layer`,
`--like-where` or `--like-sql`); CRS rules are those of `vector-clip`. A rectangle
(a bbox, `--only-bbox`, or a polygon that is an axis-aligned rectangle) selects the
pixel window it covers. A polygon masks the
window of its envelope: pixels the polygon touches keep their values and the others
become nodata (0 when the raster has none). `--add-alpha` adds an alpha band that is 0
outside the polygon. A region reaching beyond the raster is an error unless
`--allow-bbox-outside-source`. Rotated and bottom-up rasters, and rasters whose columns
run east to west, are not supported. An extent with a CRS on a raster without one is
taken in the raster's coordinates, with a warning, as in GDAL. When a polygon edge
passes exactly through a pixel corner, the pixels kept can differ from GDAL's (by one
pixel in the conformance case). A source with a dataset mask keeps the window's mask in
a GeoTIFF or COG output and is refused for any other format (as `convert`); a polygon
clip applies the mask instead (masked pixels become nodata or alpha 0), which GDAL's
cutline warp does not.

Known gaps: a raster without a geotransform is clipped in the fallback pixel grid
terrio's reader gives it, where GDAL refuses it.

The raster's dataset and band metadata items are kept, except for dataset `STATISTICS_*`, `PCRASTER_*`,
`NC_GLOBAL#*` and `BAND_<n>#*` items, the `.prj` text of a text grid and the `TIFFTAG_*` items of a
GeoTIFF, which GDAL keeps. As in GDAL, a clip smaller than the raster also leaves out `CACHE_PATH`,
band `STATISTICS_*` and, for a bounding box, `NITF_BLOCKA_*` items. A polygon clip is a warp, and
leaves out what `terrio warp` does. A bounding box smaller than the raster keeps the band's unit,
which GDAL loses. With `--add-alpha`, no band items, descriptions or units are kept, as in GDAL.

## Spatial join

`terrio spatial-join` gives each feature of a dataset the fields of the features of another
(`RIGHT`) that it meets:

```sh
terrio spatial-join samples.parquet zones.gpkg labelled.parquet
terrio spatial-join buildings.gpkg districts.gpkg labelled.gpkg --predicate within --how left
```

There is one output feature per pair, in the order of the input then of `RIGHT`, with the geometry
of the input: a point in two overlapping zones is written twice. Identifiers are sequential from 1.
A FlatGeobuf output with an index has them in the order of the index.

- `--predicate` is what a feature of the input must be to one of `RIGHT`: `intersects` (default, they
  have at least a point in common, so touching is enough), `within` or `contains`. As in GeoPandas
  and PostGIS, a point on the edge of a polygon intersects it and is not within it.
- `--how inner` (default) writes the features with a match, `--how left` all of them, with null for
  the fields joined to those without a match.
- `--layer` and `--right-layer` choose the layer of a dataset with several.

The fields of `RIGHT` follow those of the input. One whose name is taken, whatever its case, gets
the suffix `_right`. Null and empty geometries, and those with a coordinate that is not finite, have
no match. The relations are planar, in XY, and those of an invalid polygon are not defined: repair it
with `make-valid`. Both layers need the same CRS: reproject one with `convert --t-srs` otherwise.

`RIGHT` is held in memory. The input is read a chunk at a time where `convert` does; from a
GeoPackage or GeoParquet file, an inner join reads only the features near `RIGHT`. In a GeoParquet
output, the columns of `RIGHT`, and those of the input, keep their types where they come from a
GeoParquet file, such as the lists of an embedding (see [GeoParquet](formats.md#vectors)). A struct
of `RIGHT` becomes a column per member, and the keys of 8 or 16 bits of a dictionary become keys of
32 bits. An input that `convert` reads whole, `--append`, and `--lco SORT_BY_BBOX=YES` from a non-GeoParquet
input give the types of terrio's vector model: a list is JSON text there, and a `Float32` a
`Float64`.

In Python, `terrio.spatial_join(left, right, dst=None, *, predicate="intersects", how="inner",
layer=None, right_layer=None)` returns a `Layer`, or writes the file `dst`, a new one, without
holding `left` in memory where it can be read a chunk at a time. The columns keep their types when
`left` and `right` are paths and `dst` is given, not in a `Layer` or from a GeoDataFrame. JavaScript has
`spatialJoin(left, right, {predicate, how, layer, rightLayer})`, Rust
`ops::spatial_join::spatial_join` and, for a GeoParquet file as `RIGHT`, `SpatialJoin::from_parquet`.

## Vector clipping

`terrio vector-clip` clips points, lines and polygons to a bounding box, a
polygon/multipolygon supplied as WKT or GeoJSON, or a dataset template:

```sh
terrio vector-clip roads.gpkg clipped.gpkg --bbox=-115.2,36.1,-115.1,36.2
terrio vector-clip places.fgb clipped.geojson --geometry 'POLYGON ((0 0,2 0,2 2,0 2,0 0))'
terrio vector-clip parcels.gpkg clipped.gpkg --like zones.gpkg --like-layer study_area
terrio vector-clip roads.gpkg clipped.gpkg --like dem.tif
terrio vector-clip parcels.gpkg clipped.gpkg --like zones.gpkg --like-where 'keep=1'
```

Supply exactly one of `--bbox`, `--geometry` or `--like`. Bbox and WKT coordinates
use each input layer's CRS unless `--bbox-crs` or `--geometry-crs` is supplied;
GeoJSON defaults to WGS84 or its embedded CRS. Only the clipping region is
reprojected; input coordinates and CRS are retained. Region vertices are transformed
without densification, so edges are straight in the input CRS after reprojection,
as in GDAL vector clipping. `--layer` selects input
layers. A vector template's polygons are unioned, with `--like-layer`,
`--like-where` or `--like-sql` selecting/filtering its features. SQL uses Terrio's
existing documented vector SELECT subset. A template point or line is skipped with a
warning, as in GDAL. A template with no polygon, including a filter selecting no
polygonal features or a template of only null geometries, is an error ("no clipping
geometry found", as GDAL's), and nothing is written. Raster templates use rectangular
bounds, including rotated-grid bounds; lazy raster pixels are not decoded.

Polygon holes and boundary points/lines are included. Null/empty intersections
are omitted. Single geometry layers split multipart results and discard
lower-dimensional contacts, as GDAL does. Multi geometry layers retain their
declared type, except curve types (below); unspecified/collection layers retain
boundary-only intersections. Curves are clipped as straight segments, so a layer
declared with a curve type (`CircularString`, `CompoundCurve`, `CurvePolygon`,
`MultiCurve`, `MultiSurface`) is declared with its straight counterpart
(`LineString`, `Polygon`, `MultiLineString`, `MultiPolygon`), as `simplify` and
`segmentize` declare it. GDAL's `-clipsrc` keeps the declared curve type.
Attributes, schema, layer name and CRS are retained, with output IDs sequential
from 1. Points retain Z/M; line cuts interpolate source Z/M, while constructed
polygon topology is XY.

A line is also cut where it meets itself or another line of its multi-line, and
where a vertex touches the region's edge, as GDAL's GEOS overlay cuts it. A line
crossing itself comes out as one line per loop and tail, in the order along the
source, and a piece that lines retrace is emitted once. A crossing takes the mean
Z/M of its two segments; a vertex lying on another segment gives its own Z/M to
the meeting.

Between GeoParquet files, each attribute column keeps its type, such as the lists of an
embedding, `Float32` or small integers (see [GeoParquet](formats.md#vectors)), and the features are
clipped a chunk at a time. With `--append`, or when the output is the input, the layer is read
whole: lists stay lists, but small integers become `Int32` and `Float32` becomes `Float64`.

Invalid geometries are refused; repair them first with
`make-valid`. From a local FlatGeobuf, GeoPackage or GeoParquet file, only the
features near a `--bbox` or WKT region given in the input's CRS are read, so an
invalid geometry far from it is not refused. Exact inclusion at a transformed
boundary can differ from GDAL by a few floating-point units. Reprojection does not snap input points to the
transformed boundary. If a polygon result cannot be
reconstructed as valid geometry at floating precision, clipping returns an error
rather than silently dropping features or accepting the coarser integer-grid result.

Outputs use the usual vector format inference, `--format`, `--output-layer`,
`--append` and `--overwrite` options. Existing outputs are refused unless an
explicit write mode is selected. This is a preflight existence check; the shared
vector writers do not guarantee exclusive publication against a concurrent writer.
GDAL-specific creation/open options, upsert and
skip-errors are not separate options of this command.

Rust uses `ops::vector_clip::{clip, ClipRegion, ClipTemplateOptions}`. Python
`terrio.clip_vector(src, bbox=[...])` returns one `Layer` (choose `layer=` when
needed); unlike the CLI and JavaScript, Python does not return several input
layers in one call. `geometry=`, `like=`, `crs=`, `like_layer=`, `like_where=` and `like_sql=`
provide the corresponding options. Python accepts vector/raster paths and
in-memory data as templates. JavaScript `clipVector(src, {bbox: [...]})` returns
a `Dataset`, with `geometry`, `like`, `crs`, `layers`, `likeLayer`, `likeWhere`
and `likeSql`; templates may be `Dataset`s, uploaded bytes or vector GeoJSON.

## Check polygon coverages

`terrio check-coverage counties.gpkg invalid.gpkg` reports invalid polygon boundary
segments: overlaps, duplicated interiors and mismatched nodes on shared edges.
`--maximum-gap-width 10` additionally flags narrow gaps in input CRS units; zero
(the default) disables gap detection. Gaps narrower than the threshold require
sufficiently long, nearly parallel edges, following JTS/GEOS coverage validation.
Use a projected CRS when the threshold should represent metres.

Each input polygon must individually be valid; repair it before checking the
coverage. Polygon and multipolygon features are supported, including holes.
Nulls and geometry collections are rejected. Gap searches clamp overflowing
search bounds; unrepresentable projections return an explicit precision error.
The operation loads the layer into memory and uses indexed edge and interior tests; it does
not fix or simplify the coverage.

Output is a MultiLineString layer called `invalid_edge`, with
CRS and original XY edge coordinates retained after consecutive XY repeats are
normalized. Diagnostic lines are two-dimensional even for Z/M inputs, matching
GDAL. Source attributes
are omitted, and output IDs are sequential from 1, as in GDAL.
`--include-valid` retains valid source features with empty line geometry,
maintaining one-to-one correspondence. Multiple selected input layers are checked
independently and named `invalid_edge_{input_layer}`; use `--layer` to select input
layers or `--output-layer` to name a single result. The usual vector output format,
append and overwrite options apply. This command also supplies the MCP tool.
Terrio has one geometry field per layer; GDAL geometry-field selection, upsert,
skip-errors, no-create-empty-layers, GDALG output and GDAL driver-specific
options are outside this command's subset.

Rust exposes `ops::coverage::{check_coverage, CoverageCheckOptions}`. Python
`terrio.check_coverage(src, maximum_gap_width=0.0, include_valid=False, layer=None)`
returns one Layer, accepting the usual vector path, dataset, layer or GeoJSON
inputs. JavaScript `checkCoverage(src, {maximumGapWidth: 0, includeValid: false})`
returns a Dataset and checks each input layer independently.

## Simplify polygon coverages

`terrio simplify-coverage counties.gpkg simplified.gpkg --tolerance 100` applies
Visvalingam-Whyatt simplification to common coverage edges. The tolerance is the
square root of the triangle-area threshold, in input CRS units. Shared nodes
and matching boundaries remain consistent across adjacent features. Use a
projected CRS for metre-based tolerances. `--preserve-boundary` retains exterior
and hole boundaries, simplifying shared internal edges only.

Input polygons must individually be valid and form a valid coverage; run
`check-coverage` first. The operation materializes each layer and does not repair
invalid coverages. Polygon and MultiPolygon features, including empty polygons,
are supported. Null and non-polygon active inputs are rejected. The feature,
polygon-part and hole counts and Polygon/MultiPolygon kinds are retained. Rings
can simplify to three distinct vertices (four coordinates with closure), matching
GDAL 3.13.3 with GEOS 3.14.1. Attributes, names and CRS are retained. Output feature
IDs are sequential from 1, as in GDAL's default writer.

`--layer` selects input layers. `--active-layer NAME` processes one selected
layer and copies the other selected layers, including non-polygon data; output
IDs are new in those layers too. An unknown active name is an error. Standard
vector format, output-layer, append and overwrite options apply. GeoPackage
output retains the input declaration, including `Unknown`, instead of inferring
a concrete type from homogeneous features. GDAL geometry-field selection,
upsert, skip-errors, GDALG output and driver-specific options are outside this
command's subset. The command also supplies the MCP tool.

Rust exposes `ops::coverage_simplify::{simplify_coverage, simplify_coverage_layers,
CoverageSimplifyOptions}`. Python
`terrio.simplify_coverage(src, tolerance, preserve_boundary=False, layer=None)`
returns one Layer. With `active_layer="counties"`, it returns a `VectorDataset`,
simplifying that layer and copying the other input layers. `layer` and
`active_layer` are mutually exclusive. JavaScript
`simplifyCoverage(src, tolerance, {preserveBoundary: false, activeLayer: "counties"})`
returns a Dataset, copying inactive layers. Inputs use the usual vector paths,
datasets, layers and GeoJSON forms of their respective bindings.

For general GeoPackage writes, Rust `VectorWriteOptions`, Python `Layer.write`,
`Layer.to_bytes`, `VectorDataset.write` and `write_vector` offer
`preserve_declared_geometry_type=True`. JavaScript `Dataset.toBytes` accepts
`preserveDeclaredGeometryType: true`. This option applies to GPKG output and
retains base geometry declarations when creating/replacing layers; appending to an existing
layer keeps its base geometry declaration, with dimension flags promoted to
optional when needed to retain mixed layouts. The existing default infers the common
feature type. The pure Rust GeoPackage encoders preserve M values by default, independent
of this option, for native files, memory outputs and streams. Mixed measured
and unmeasured geometries use optional M declarations, preserving their layouts. Streamed Z flags
also reflect any coordinate with Z, matching the encoded payload even when the
first coordinate is two-dimensional; absent ordinates are encoded as zero. This
intentionally changes the default streaming and whole-layer output: later Z
values previously dropped in that layout now survive, and vertices lacking Z
receive `0.0`. Missing M ordinates within a measured geometry likewise receive
zero. This encoding rule applies independently of declaration preservation.
Ordinary updates retain the in-place transaction path, with the
existing atomic rewrite fallback when in-place editing is unsupported.

General CLI writers currently infer geometry declarations and do not expose a
`preserve_declared_geometry_type` flag. `simplify-coverage`, and `set-geom-type` with
`--layer-only --geometry-type TYPE` or `--geometry-type GEOMETRY`, enable declaration
preservation for their GeoPackage output. This is a scope limit of the general CLI/MCP writer options; the simplification operation itself preserves declarations
across all public surfaces.

Retained simplified vertices keep their Z values; GEOS drops M values from active
polygon layers. Inactive layers retain their coordinates, including Z and M in
GeoPackage output. Unknown GeoPackage declarations allow optional Z. The shared
Layer model does not store source required/optional dimensional declarations, so
this option cannot reproduce those hints for empty layers or explicitly required
Z/M declarations. This is a metadata limitation even when coordinates match.

Coverage simplification follows GDAL 3.13.3 / GEOS 3.14.1 and JTS when
reassembling shared edges: exterior/hole vertex direction can change with input
feature order. Ring direction is not preserved; polygon roles and topology are
preserved. For example, reversing the two-feature shared-zigzag fixture yields
signed exterior areas +8 and -8 in both Terrio and GDAL.

For `simplifyCoverage`, JavaScript `layer` selects a single output layer and is
mutually exclusive with `activeLayer`, which copies inactive layers.
Interior shared-span vertices take Z from the representative edge encountered
first. Shared endpoints use the preceding output span's Z; the first ring
vertex uses the following span's Z. Neighbors can therefore retain different
endpoint heights. Per-feature heights on shared spans are not independently
preserved.

With `preserve_declared_geometry_type` (JavaScript
`preserveDeclaredGeometryType`), GeoPackage writers reject non-null features
incompatible with a concrete declared type. Unknown declarations accept every
geometry; GeometryCollection declarations also accept multipart subtypes.

Mixed 2D/3D features use optional Z by default in every pure-Rust GeoPackage
whole-layer, memory and streaming writer, independently of the preserve option;
append/update also promote the declaration when needed. Null geometries do not
force Z or M to optional. A typed-empty geometry encoded with an XY WKB type
still counts as 2D for this registration, unlike SQL NULL.

## Clean polygon coverages

`terrio clean-coverage input.gpkg output.gpkg` snaps and nodes polygon
boundaries, assigns overlaps to a neighboring source feature and optionally
fills enclosed narrow gaps. This is a pure-Rust operation. Each polygon must
individually be valid; use `make-valid` first for invalid polygons. Null and
non-polygonal active features are rejected before output creation; inactive
layers are copied without applying this restriction.

- `--snapping-distance D`: planar distance in input CRS units. The default
  negative value selects extent diameter / 1e8; zero disables proximity snapping.
- `--merge-strategy longest-border|max-area|min-area|min-index`: choose overlap
  ownership, breaking ties by input order. The default is `longest-border`.
  Area/border scores use already assigned faces, including earlier overlaps.
- `--maximum-gap-width W`: merge enclosed gaps whose maximum inscribed diameter
  is at most W, into the neighbor with longest common boundary. Zero disables
  filling. Open inlets are retained. Holes are treated as enclosed gaps.
- `--active-layer NAME`: clean one selected layer and copy inactive layers.
  The standard `--layer`, output format/name and append/overwrite options apply.

The whole selected layer is materialized. Planar topology uses XY; representative Z
vertices are retained and intersection elevations are interpolated. Active-layer
M values are dropped. Output attributes and CRS survive, with sequential IDs;
removed/covered features retain empty Polygon geometry. Geographic coordinates
use degrees: reproject before supplying distances in metres. This operation can
alter boundaries and a merged narrow gap can introduce a spike. Ownership is
classified against the original input polygons after snapping, matching JTS.
General gap widths use a bounded inscribed-circle search with tolerance
0.0001 times the requested radius. If the iteration bound is exhausted without
finding a larger radius, the gap is classified within the width. Near-threshold
or pathological gaps can therefore be approximate. Triangles and convex
quadrilaterals use the exact radius shortcut.

Rust exposes `ops::coverage_clean::{clean_coverage, clean_coverage_layers,
CoverageCleanOptions, CoverageMergeStrategy}`. Python
`terrio.clean_coverage(src, snapping_distance=-1, merge_strategy="longest-border",
maximum_gap_width=0, layer=None)` returns a Layer; `active_layer="name"` returns
a VectorDataset and is mutually exclusive with `layer`. JavaScript
`cleanCoverage(src, {snappingDistance, mergeStrategy, maximumGapWidth,
layer, activeLayer})` returns a Dataset. The CLI also supplies the MCP tool.
Without `layer` or `activeLayer`, CLI and JavaScript process every input layer,
following their dataset return/output contracts. Python's default returns one
Layer and requires `layer=` when its source has multiple layers. `active_layer=`
(or `activeLayer`) cleans the named layer and copies the others on both bindings.

Coverage cleaning can have multiple ordering-dependent results for interacting
overlaps. GDAL 3.13.3 / GEOS 3.14.1 itself changes longest-border ownership when
only the starting vertices of unchanged polygon rings are rotated. Terrio uses
a fixed graph traversal; per-feature ownership need not match one particular
reference traversal. The comparer reports such differences explicitly: it checks
exact cyclic-input reference alternatives, then independently replays greedy
ownership on GDAL-polygonized input faces when necessary. Both results must have
a legal complete merge order, preserve the input union, attributes, IDs and CRS,
and pass GDAL coverage validation. Per-feature geometric equality is not claimed
for these cases; Polygon/MultiPolygon types may follow the differing owners.
The ordinary per-feature geometric tolerance is not widened.

Cleaning infers output geometry declarations from the result. A one-part result
is Polygon, including when the input GeoPackage declares MultiPolygon. This
reflects the topology operation's Polygon collapse; coverage simplification
separately supports preserving its input declaration.

## rasterize

```sh
terrio rasterize INPUT OUTPUT (--burn VALUE | -a FIELD) (--tr X Y | --ts W H | --like RASTER | --background RASTER) [options]
```

`-l`, `--sql`, `--where`, `--te`, `--tap`, `--ot`, `--init`, `--a-nodata`, `--at` (all touched),
`--add`, `--a-srs`. Points, lines and polygons are burned with GDAL's algorithms, pixel for pixel.

To edit a DEM with elevation attributes from a polyline or polygon shapefile, copy the DEM
as the background. Uncovered pixels retain their original elevations over its full extent:

```sh
terrio rasterize edits.shp edited_dem.tif --background dem.tif --attribute Elevation
# Raise or lower existing elevations by a signed attribute, rather than setting absolute heights:
terrio rasterize edits.shp adjusted_dem.tif --background dem.tif --attribute Offset --add
```

`--like` copies only a raster's grid (for GeoTIFF, reading only its header); `--background` copies its pixels, grid, type, metadata
and nodata declarations. Without `--sql`, streamed vector formats are burned chunk by chunk
without loading the whole vector dataset into memory (using stored header/metadata bounds when
available, as GDAL does, or a streamed bounds pass when `--te` is omitted and the grid needs the
layer extent; pass `--te` if a file's stored bounds may be stale). The input
remains unchanged; the output is written
as a whole new raster, not updated tile by tile. Background rasters are read into memory.
Cached statistics are removed because the edits can change them.
All bands are edited: a single burn or attribute value applies to each, or give one burn
per band. Vectors are reprojected when both CRSs are known and different. If either CRS is
unknown, coordinates are used as given; the caller must ensure they use the same CRS.
North-up, real-valued affine rasters
are supported. `--background` refuses `--like`, `--tr`, `--ts`, `--te`, `--tap`, `--ot`,
`--init`, `--a-nodata` and `--a-srs`, which would redefine the background.
> **Nodata and elevation offsets:** `--add` also adds to covered nodata samples, as GDAL does.
> A void of -9999 plus -2.5 becomes -10001.5 and is then marked valid because it no longer
> equals the nodata sentinel. NaN remains NaN. Check voids before using additive DEM edits.

Separate internal or sidecar validity masks are not copied by this in-memory operation;
output nodata masks follow the edited values. Overlapping features replace in input order or
add once per line or polygon feature with `--add`; points add per coordinate, so multiple
points within one pixel accumulate even in a single MultiPoint, as GDAL does.
`--where` can select the edits. A packed background retains its `NBITS` width only when the
edited values still fit; otherwise packing is dropped for the whole raster and output uses
the full width of the sample type. The TIFF writer uses one stored width for all bands.

Burn and add values use **stored sample units**; band scale and offset are retained but
are not applied to the edits. Convert physical heights or height offsets to stored units
first. For example, with scale 0.1 and offset 0, burning 100 stores 100 and represents a
physical height of 10; burn 1000 to represent a physical height of 100.

The same operation is `terrio.rasterize("edits.shp", background="dem.tif", attribute="Elevation")`
in Python, `rasterize(edits, { background: dem, attribute: "Elevation" })` in JavaScript
(datasets or bytes), and `ops::rasterize::rasterize_on` in Rust.

For new rasters without `--background` or `--init`, pixels start at `--a-nodata` when given, otherwise at 0.
Explicit `--init` values take precedence, including 0. This matches GDAL's new GeoTIFF
background. Terrio uses this policy for all output formats and in-memory rasters; GDAL's
initialization is driver-dependent (for example, its ENVI output defaults to 0).
Additive burns (`--add`) start from this background: nodata -1 plus a burn of 7 yields 6.
Use `--init 0` to accumulate from zero. Integer output types require a finite, integral
nodata value within the type's range; unrepresentable nodata is refused. Finite Float32 nodata
outside the Float32 range is also refused, before it can overflow or lose its validity mask.
With a saturating integer background or NaN nodata, additive burns can remain at nodata;
use `--init 0` to accumulate from zero.

## vector-grid

```sh
terrio vector-grid invdist stations.gpkg temp.tif --zfield temp --power 2 --radius 50000 --max-points 12
terrio vector-grid linear samples.gpkg dem.tif --extent 636000 848930 637180 849500 --resolution 5 5
terrio vector-grid count places.shp density.tif --zfield pop_max --radius 3 --ot UInt16
terrio vector-grid "invdistnn:radius=4:max_points=8" places.shp idw.tif --zfield pop_max --where "adm0name = 'Peru'"
```

Grids scattered vector points into a raster, as GDAL's `gdal vector grid` and `gdal_grid` do.
It is a separate command from [`grid`](#grid), which grids point clouds the way PDAL's
`writers.gdal` does. Every vertex of every geometry is a point (lines' and polygons' too), with
the value of `--zfield` or its Z (0 for 2D points); `--zoffset` is added, then `--zmultiply`
multiplies. The algorithm is the first argument, or a GDAL algorithm string
(`invdist:power=3:radius1=500:radius2=300`) whose parameters the options override:

| Algorithm | GDAL | Parameters |
|---|---|---|
| `invdist` (default) | inverse distance to a power | `--power` (2), `--smoothing`, `--radius` or `--radius1`/`--radius2`, `--angle`, `--min-points`, `--max-points` (with a radius), per-quadrant limits (then `invdistnn`) |
| `invdistnn` | inverse distance of the nearest points | `--power`, `--smoothing`, `--radius` (1), `--min-points`, `--max-points` (12), per-quadrant limits |
| `average` | moving average | ellipse, `--angle`, `--min-points`, per-quadrant limits, `--max-points` (with them) |
| `nearest` | nearest neighbour | ellipse, `--angle` |
| `linear` | linear in the Delaunay triangulation | `--radius`: the nearest point outside it within this distance; 0 for the nodata value; by default any distance |
| `minimum`, `maximum`, `range`, `count`, `average-distance`, `average-distance-points` | data metrics | ellipse, `--angle`, `--min-points`, per-quadrant limits (not `average-distance-points`) |

The per-quadrant limits are `--min-points-per-quadrant` and `--max-points-per-quadrant`.
`--nodata` (0 by default) fills nodes without enough points; when it is given (here or in the
string), it is declared as the bands' nodata value, as `gdal_grid` does. Nodes are the cell
centres. The grid is `--extent` (by default the layer's, before `--where` and `--bbox`, as
Shapefile and GeoPackage report it), `--size` (256 × 256 by default) or `--resolution` (with
`--extent`: `(|max - min| + res / 2) / res` cells, the cell size then the extent over that).
`--layer` grids several layers into a band each; `--sql` grids a query result; `--bbox` keeps
the points strictly inside a rectangle (`-clipsrc`). `--ot` sets the type (Float64 by default),
`--crs` the CRS (by default the layer's; points are not reprojected).

NaN geometry Z values are skipped; NaN values supplied through `--zfield` can
propagate into the result, matching GDAL 3.13.3. Input layers requested by name must
all exist. Native path-based GeoPackage selections are case-insensitive; in-memory and JavaScript
byte/Dataset selections use exact names. Validating a file-stem alias can reread the source to confirm that it originally
has only one layer; use the actual layer name to avoid that extra read on large inputs.

Without a search radius, `invdist` visits all input points for each output cell;
its work grows with cells times points. Output allocation is bounded, but runtime
is not bounded by a separate work budget. Use a smaller grid or an appropriate
search radius for large inputs.

`average-distance-points` evaluates every pair in each node's search neighborhood;
work is quadratic in that neighborhood's point count. Float32 and other typed outputs are converted from
an f64 working grid, so both buffers can coexist (about 768 MiB for f64 plus Float32 at
the 2^26-cell limit, before inputs and indexes). Limit the search radius for
dense inputs.

The algorithms are ported from GDAL 3.13's `gdalgrid.cpp`: the search ellipse and its
rotation, GDAL's switch from scanning every point to searching its quadtree above 100 points,
and the order the quadtree returns points in (which decides ties and the rounding of sums) are
reproduced. With one zero ellipse semi-axis, the scan accepts an unbounded line through
the node while the quadtree search clips its candidates to a square of half-width equal
to the other semi-axis; Terrio preserves this GDAL 3.13.3 behavior across the threshold.
Unbounded `average`, `minimum`, `maximum`, `range` and `count` compute their constant
value once per output block. Many cases agree exactly; linear triangulation and SIMD arithmetic have the
tolerances and known differences reported in
[Testing](testing.md#vector-gridding-and-linear-referencing-against-gdal). Known differences:

- GDAL computes the default `invdist` (power 2, no smoothing, no radius) with AVX or SSE, in
  single precision with approximate reciprocals, unless `GDAL_USE_AVX=NO` and
  `GDAL_USE_SSE=NO`; terrio computes in double precision, as GDAL's scalar code.
- Grids are materialized in memory and limited to 67,108,864 cells across all bands
  (512 MiB of Float64 values before conversion); allocation failure returns an error.
- `linear` triangulates with spade rather than qhull. The triangles of scattered points are
  the same, but their vertex order (and so the last bits of the interpolation) can differ, and
  the ties of co-circular points (a regular grid's squares) are broken differently.
- GDAL 3.12 scanned every point for a rotated ellipse (and refused rotation with per-quadrant
  limits); 3.13, as terrio, searches its quadtree: sums can differ in their last bits from 3.12.
- Like GDAL 3.13.3, `linear` skips triangles whose barycentric determinant has absolute
  value below 1e-5. Small geographic triangles can therefore produce nodata with radius 0;
  use a suitable projected CRS for those inputs. Coordinates outside the triangulator's
  supported numeric range are rejected. Collinear points have no triangulation:
  Terrio returns nodata, while GDAL 3.13.3 reports a triangulation failure and leaves
  its initialized nodata output. The default nearest fallback does not fill that case.
- Zero-width or zero-height extents are rejected before allocating; GDAL can emit a
  noninvertible transform for these inputs. Reversed x bounds retain negative pixel width,
  matching GDAL.
- With `--sql`, `gdal_grid` writes no CRS; terrio keeps the query result's.
- `-clipsrc` with a geometry or a datasource, `-spat` and `-co` other than terrio's raster
  output options are not supported.

Search-axis signs follow GDAL: for more than 100 points, negative semi-axes can use
a different candidate path from positive axes and yield a different result. They
are not normalized to magnitudes.

## lineref

```sh
terrio lineref create --lines path.shp --points mstones.shp --position-field pos --step 1000 parts.gpkg
terrio lineref get-pos --parts parts.gpkg -x -1.4345 -y 51.9497
terrio lineref get-coord --parts parts.gpkg -m 15977.724709
terrio lineref get-subline --parts parts.gpkg --begin 13300 --end 17400 subline.gpkg
```

Linear referencing, as GDAL's `ogrlineref` (`-create`, `-get_pos`, `-get_coord`,
`-get_subline`). `create` cuts the route (the first feature of `--lines`, or with
`--line-field` and `--point-field` each route with its reference points; `--id-field`, default
`uniq_uid`, receives the route identifier) into parts `--step` positions long, from reference
points (milestones) carrying their positions in `--position-field`. Points farther than 10 units
(0.00008983153 degrees for a geographic route) from the route are ignored, the route is reversed
when it runs against the points, and the parts before the first and after the last point are
measured in the UTM zone of their middle for a geographic route. Each part has its first and
last positions (`beg`, `end`) and its length per position unit (`scale`).

`get-pos` prints the position of a point on the nearest part, `get-coord` the `x,y,z` of a
position on each part strictly spanning it (both with six decimals, as `ogrlineref -quiet`;
`--json` for full precision), and `get-subline` writes the route between two positions. As
ogrlineref, positions are rounded to six decimals in its part lookups. `--layer-name` names
the output layer (by default the file's stem); `--lines-layer`, `--points-layer` and
`--parts-layer` choose input layers. Like GDAL, an initial route stretch before the
first retained picket can produce a zero position span and a non-finite `scale`;
avoid such inputs when using the resulting parts for position lookup. With exactly two
milestones at the route endpoints, creation produces no parts, matching GDAL 3.13.3;
include an intermediate milestone when using this case. Creation is limited to 100,000
pickets to bound memory use; increase the step for longer routes. Subline extraction rejects
duplicate start positions rather than silently mixing routes. With route identifiers, the first
feature for each identifier is used even if its geometry is missing; a later line does not
replace it, matching GDAL 3.13.3. Only single-LineString parts contribute to `get-subline`;
missing geometries are skipped as in GDAL, so validate externally edited parts to avoid gaps.
Coordinate lookups interpret null scale as zero, as GDAL 3.13.3 does; zero and negative
scales clamp to the part's first vertex. Position lookups currently copy each part's vertices, and text-to-number conversion tries
numeric prefixes; repeated lookups and unusually long numeric strings can be expensive.

For repeated queries, open parts once as a Python VectorDataset/Layer or JavaScript Dataset.
Path, byte and GeoJSON inputs are read/parsed anew on each call. Lookup edge behavior follows
OGR: positive-infinite scale clamps coordinates to the last vertex and contributes zero
position offset; null scale is zero. Malformed single-vertex parts can produce OGR's -1
projection value. Use normally generated parts for meaningful reference positions.

Grouped route failures are reported as per-route warnings; as with ogrlineref,
creation can succeed with an empty output if every selected route fails.

## INTERLIS import

```sh
terrio interlis-import transfer.xtf cadastre.gpkg --epsg 9377 --json
```

Writes an INTERLIS 2.3 transfer file (XTF) as a GeoPackage. Without `--models` it is read without
the `.ili` model and every value is text (see [With the models](#with-the-models) below). The
tables of the classes are those of `terrio convert` (see [INTERLIS](formats.md#interlis)); the
references are also recorded as relations of the
[Related Tables extension](https://docs.ogc.org/is/18-000/18-000.html), in
`gpkgext_relations`, joining `fid`s:

- A reference attribute or embedded role of a class gets the mapping table `Topic.Class__name`.
- A class whose objects have no `TID` and two reference fields is an association, with the
  mapping table `Topic.Association__link`.
- A relation joins two tables, so references to several classes are split, one mapping table
  each, named after the classes too.

Not related, and counted in the report: references to objects the file does not hold (including
a `BID` naming another basket than the object's), association objects lacking one or both of
their references, references inside structures, and classes without `TID` with one or more than
two reference fields in the file. Two objects with the same `TID` are an
error. `--epsg` sets the CRS of the geometries, without reprojecting. The output is replaced only
when the import succeeds, and a pending write-ahead log or hot journal beside it is refused;
memory grows with the number of objects. The driver allow-list applies to the input, as in `convert`;
it does not cover the `--models` paths, which are read as given, so a model path is as trusted as
any other path the command is given. A model file must be a regular file of at most 16 MiB, all of them together at most 128 MiB, and
`--models` is refused in restricted MCP tool calls. An attribute named `TID` in the file is written to
the column `TID_1`, with or without `--models`, as `TID` is the identifier of the object; two attributes
that both end up in `TID_1` (in one object or in two objects of a class) are an error.
As with `convert`, an attribute named `fid`, the key
column, is an error.

GDAL names a relationship after its two tables, so of several relations between the same two
tables it lists one; all of them are in `gpkgext_relations`. The input is a local file: `/vsizip/`
and other virtual paths, which `convert` reads, are not.

### The layout of ili2gpkg

`--ili2db` (with `--models`) writes, instead of the above, the GeoPackage that `ili2gpkg
--schemaimport --nameByTopic --createBasketCol --createFk --createFkIdx --createEnumTabs` creates for
the model the file names: the GeoPackage tables with ili2gpkg's spatial reference systems, the tables
of the classes, the `T_ILI2DB_*` system tables that describe the mapping and `T_KEY_OBJECT`. ili2gpkg
opens the result: a model of one class, with no objects, was imported into it and exported. `/** */` comments before a class describe its table,
and `!!@ ili2db.dispName` names a class or an attribute, as in ili2gpkg. The `!!@` lines before one
element are read as one annotation, joined with `;`. With `--ili2db`, one that is not `key=value`
pairs, such as `!!@ flag` or an unquoted value with a space, is refused, as in ili2gpkg, before the first
token of a model, topic, class, structure, association, view, graphic, function, constraint, attribute
(`CONTINUOUS`, `SUBDIVISION` or else its name) or `SIGN` or `REFSYSTEM` basket, before the name of a unit,
parameter, domain or role, and before an enumeration element in the type of a domain or an attribute. It
is not checked, although `ili2c` refuses it, before an enumeration element in the type of a model or
class parameter or of a function argument, before the name of a line form, before a name after
`OBJECTS OF` in a basket, or before a view attribute; nothing inside a view or a graphic is checked.
Before other tokens (the keywords
`DOMAIN`, `UNIT`, `PARAMETER`, `ATTRIBUTE`, `OID`, `BASKET`, `END`, the name after `CLASS`) and at the end
of the file it is ignored, and the plain import ignores it everywhere.

It is a first step: the transfer file must be empty (baskets are not recorded), and only classes with
`TEXT`, `MTEXT`, numeric, `BOOLEAN`, `INTERLIS.XMLDate`, `INTERLIS.XMLDateTime`, `INTERLIS.XMLTime` and
enumeration attributes are written. A numeric type is `INTEGER` when its bounds are whole numbers and `DOUBLE`
otherwise, and its unit is recorded as ili2gpkg does; a boolean also gives the table `aboolean`. An
enumeration, written in the attribute or in a domain of the model or of a topic (also `EXTENDS` or `ALL OF`
another), is a `TEXT(255)` column and gives a table of its values as ili2gpkg writes it: a hierarchy is
flattened to its leaves (`b.b1`), the `/** */` comment before a value is its description, and `ORDERED` and
`CIRCULAR` number the values. ili2gpkg writes the tables of the enumerations in no fixed order, and
terrio writes them by name. A class hierarchy is written as ili2gpkg does with its default strategy: an abstract
class has no table, a class with no base class or with an abstract one has its own, and a class that extends an abstract class of another model has the attributes of the abstract classes above it as columns (nearest first), and those classes are named in the system tables but have no table (the structures they use are written, with a column in the table of the structure for each class that has them); a class with a concrete
base class keeps its columns in the table of the class above it, which gets a `T_Type` column; an abstract class that
a role points to has a table too. An association with two roles, no attributes and one role that admits a single object
is a column of the table of the class on the other side that refers to the class of the role; any other association
has a table with one `NOT NULL` column per role and its attributes, and a `UNIQUE` column when it has attributes and
one role admits several objects. A structure has a table with a `T_Seq` column (named without a topic prefix when
declared outside a topic), and an attribute that has it as its type, alone or in a
`BAG` or a `LIST`, is no column of the class: the table of the structure gets a `NULL` column, named after the table of
the class and the attribute, that refers to the class. A geometry attribute (`COORD`, `POLYLINE`, `SURFACE`, `AREA`, also through a
domain) needs `--epsg`, one of the codes of the file (2056, 3116, 4326, 4686, 9377, 21781, 32635), which is recorded as
`defaultSrsCode`; its column is `POINT`, `COMPOUNDCURVE` or `CURVEPOLYGON`, with the box of its coordinate domain in `gpkg_contents` and
its metadata in `gpkg_geometry_columns` and `T_ILI2DB_COLUMN_PROP`. A GeoPackage table has one geometry column: the first one a class declares stays in
its table, and each other one has a table named after the class and the attribute, with its own `T_Id` that refers to the class. Anything else is an error, among it objects in the file, domains that are neither enumerations nor geometries, an `EXTENDED`
attribute or class, a base class of another topic or model that extends another, or an abstract one whose chain has an association, a concrete class, an `OID AS` or a topic that extends another, a base class of an imported model that has a structure, a list or an association, a structure or an abstract class that extends one of another topic or model, a class that extends one of another topic or model and has a structure or a list, an abstract class that extends a concrete one, an abstract
class that no concrete class extends, inheritance cycles, an `ORDERED` role, an association with `OID AS` or
`EXTENDED`, an association of more than two roles with attributes, an attribute of an association that is mandatory,
transient, a boolean or an enumeration, a class outside a topic, an enumeration, inheritance or a repeated or SQL-keyword table name in structures outside a topic, a structure of another topic than the class that uses it, `ANYSTRUCTURE`,
a structure that holds itself, `OID AS`, an association, a structure of a topic or a non-enumeration domain used from an imported model, a structure of another model that uses a structure of a third, a structure of a main model used by another main model, `VIEW`, `GRAPHIC`, `SIGN` and `REFSYSTEM` definitions, and names that ili2gpkg would
change in a way terrio does not write (two enumerations whose tables have the same name, which ili2gpkg
numbers in no fixed order; a third class that repeats a name that is cut in half, which ili2gpkg does not
return from; a model and a topic of more than 17 letters on a repeated table, or a repeated enumeration table name that would be
cut; `T_Basket` or `T_Id` as an attribute, and `T_Seq` as an attribute of a structure, with which ili2gpkg fails). Long, reserved and repeated names are
written as ili2gpkg writes them. The header may name several models, each in a file of its own, in UTF-8 without a byte order mark; the models they import must be among the files given, are recorded in `T_ILI2DB_MODEL` as `ili2gpkg` records them (`M{ I1 I2}`, the imports in the order of their names), and give a table only to the enumeration domains the classes use and to the structures outside a topic that the classes use, alone or through each other, written with the model (`Lib.Est`) or, after `IMPORTS UNQUALIFIED`, without it. No other file given may define a model differently. A class that extends a concrete class of another topic or of an imported model has no table: its attributes are columns of the table of the base (with `T_Type`), which is written because it is used.
Constraints are accepted without being checked, and a `TRANSIENT` attribute has no column, as in
ili2gpkg.

The result differs from ili2gpkg's only in the dates, the program named in the `sender` setting, the
order of the rows of the system tables and the order of the columns of their composite keys, which
ili2gpkg does not repeat either. In the WebAssembly builds, which have no clock, the dates are the
Unix epoch. As ili2gpkg's, the file does not pass `gpkg-validate`.

### With the models

`--models PATH` (repeatable; each a `.ili` file or a directory of them) types the tables with the
INTERLIS 2.3 models. Without it the output is the same as before.

- The report (`--json`) always has the keys `missing_models`, `unknown_classes`, `unknown_fields`,
  `text_columns`, `empty_tables` and `missing_mandatory`: empty or zero without `--models`, which
  leaves the GeoPackage as it was.
  `unknown_fields` is a list of `{table, field}` and `text_columns` a list of `{table, column, expected,
  written, example}`: `expected` is the type of the model (`integer`, `real`, `boolean`, `date`,
  `date and time`, `structure` or `text`) and `written` is what the column is, `text` or `structure` (JSON).
- Columns are `INTEGER`, `REAL`, `BOOLEAN`, `DATE`, `DATETIME` or `TEXT` as the attribute's type
  says; structures, `BAG` and `LIST` are JSON. Enumerations stay text. `MANDATORY`, on the attribute or on its domain, is only
  reported (`missing_mandatory`, a missing geometry included), not a `NOT NULL`.
- A class of the models named in the file's header or by its objects, with no objects, is an empty table, with a
  geometry column when the model gives it one (`empty_tables`). Abstract classes get none. A file whose baskets have no
  objects (manual 3.2.5) is read with `--models`, and gives only these tables; without them it is refused.
- A value is kept as the file writes it, except as follows (the `LINEATTR` of a line is dropped, as without `--models`).
  An empty element is undefined (manual 2.8.1): NULL in a typed column, and the empty text in a text column, as without
  `--models`. A number is stored as its value, not as its text: `+1` is `1`, `1.50` is `1.5`, and `1e2` is `100.0` in a real column (in an integer column an exponent does not fit, so
  the column is text). If one value does not fit the column's type, the whole column is
  text (JSON when a value is a structure) and the report lists it with an example (`text_columns`): integers must fit 64 bits, a real
  must come back digit for digit from a double, a boolean is `true` or `false`, a date is a valid
  `YYYY-MM-DD` of the years 1582 to 2999 of the manual. A text attribute that some object writes as a structure (manual
  3.3.11.2: a text is not one) is a JSON column and is listed too, with `written` as `structure` and `expected` as `text`.
- A date and time is written as the file has it, such as `2020-01-15T17:03:31.892`: an XTF
  carries no time zone (`INTERLIS.XMLDateTime` has none, manual 2.8.7), so terrio neither adds a `Z` nor converts to UTC. ili2gpkg writes the time with
  a `Z`, converted to UTC, so the same moment differs by the offset between the two tools.
- A column that is text because of a misfit (`text_columns`) is not the type of the same column
  in a delivery without one, so appending that delivery to an earlier typed GeoPackage with
  `ogr2ogr -append` fails. Cast the column, or type the earlier one the same way.
- Names are case-sensitive in INTERLIS (manual 2.2.2), so attributes that differ only in capitals are
  two columns, each typed as the model says; GeoPackage numbers the second (`name_1`).
- A field the model lacks is kept as the file has it, text or JSON (`unknown_fields`). A class that no model given
  types is a table as without models (`unknown_classes`): one the models do not define, or one that two models
  both define under the same `Topic.Class` name, which the file's table cannot tell apart.
- A model the file names but `--models` lacks is in `missing_models`, and its classes are imported
  untyped. `IMPORTS` are resolved among the models given; one that is imported but not given makes
  the columns that depend on it text.
- The models of the header are checked whole: a class with an undefined type or an attribute called
  `fid` fails the import even when the file has no object of it, and so do two classes of one model whose
  tables would differ only in case (`Parcel` and `parcel`), which a GeoPackage does not tell apart.
- The syntax of a model is checked whole, constraints, units, views and graphics included, and a model that `ili2c`
  refuses for its syntax is refused with the line. This holds for every use of `--models`, with or without `--ili2db`:
  a model that earlier versions read although `ili2c` refuses it (a domain defined as another domain, `CONTINUOUS`
  without `SUBDIVISION`, `NO` without `OID`, a reserved word as a name) is now an error. Its meaning is read only for what the columns need (use `ili2c` to
  validate it). A syntax error,
  nesting deeper than 32 or a name over 256 characters is an error naming the file and line, and so is what would
  otherwise leave a column typed by a guess, each with its clause of the manual (2.2.5, 2.5.3, 2.5.4, 2.6.1, 2.8):
  a property the construct does not admit (`ABSTRAKT`), `EXTENDED` together with `EXTENDS`, an extension that
  does not say `(EXTENDED)`, a class that is `(EXTENDED)` with no class to extend, an attribute defined twice, and
  `MANDATORY` alone with no attribute to extend (also in a domain). A type no model defines (or a domain that refers to itself)
  is an error naming the class and attribute, as is a base class no model defines, an attribute called `fid` (the key
  of the table) and two attributes of a class that end in one column (the same name twice, as an attribute and an
  embedded role, or `TID` and `TID_1`; manual glossary «Domain of a name»). Names inside `ALL OF`, `VERTEX`, `WITH`, `FORMAT BASED ON`,
  `OID`, `RESTRICTION` and `REFERENCE TO` are not looked up, and a name of the predefined model `INTERLIS` that
  the import does not know is text. An association that extends another has its roles and attributes (2.7.1).
  The output is not written.

## GeoPackage repacking

`terrio gpkg-repack survey.gpkg --json` compacts a native GeoPackage in place. Repacking
rejects malformed table key ordering and child keys outside their parent divider
ranges, matching the stricter shared SQLite traversal used by validation.
The `gpkg-repack` MCP tool accepts the same arguments. JSON reports original and compacted
byte/page counts and the preserved SQLite page size.

Repacking rebuilds every B-tree from its encoded records, preserving rowids, SQL objects,
application/user versions, text encodings, rasters and vector metadata. It supports expression,
partial, descending and collated indexes, WITHOUT ROWID tables, overflow data, R-tree shadow
tables, and auto-vacuum/incremental-vacuum pointer maps. Physical page layouts and final sizes
can differ from SQLite VACUUM; the operation does not promise byte-identical files.

Native changes use SQLite-compatible exclusive locks and a synced rollback journal. All original
data pages, including unchanged pages and pages removed by truncation, are journaled before a
full-image write. SQLite's unused lock-byte page is excluded because its page number is a
super-journal marker. An interrupted rewrite can be recovered by SQLite.
The database pathname is checked against the locked handle before journal creation. Do not
rename or replace an open database or its parent directory during a transaction. On Unix,
directory sync errors abort before database writes; filesystems without directory fsync are
unsupported for this operation. Windows flushes the journal and database file handles; directory
entry durability follows the platform. In-memory replacement refuses a concurrent change to its
source image, allowing the caller to retry.
A database locked by another process or with a nonempty WAL sidecar is refused. POSIX locks
are process-scoped; callers must close/checkpoint same-process SQLite connections before
repacking and must not access the database concurrently through them. Native symbolic-link or
hard-linked dataset filenames, linked/special sidecars, reserved/encrypted page bytes, remote and archive paths
are refused. This is storage maintenance, not a GeoPackage specification validator.

Native in-place append/update also refuses hard-linked database targets: another alias
may have its own WAL. It rejects linked or special journal/WAL/shared-memory sidecars before
recovery; it never replays a journal through a symbolic link or hard-link alias.
Native append/update follows filename symlinks to their target and checks that target's WAL.

Unix directory-sync requirements also apply to existing native SQLite in-place edits and
recovery, including append/update. Unreadable directories and filesystems rejecting directory
fsync can fail before page writes. A sync failure after journal deletion explicitly reports
that changes committed or recovery completed but durability is unconfirmed; callers must not
blindly retry an append.

Native repacking also accepts GeoPackage contents under opaque filenames such as `snapshot.zip`;
explicit archive locations remain unsupported. On Unix, rollback journals inherit the database's
permission bits, restricted further by the process umask. A nonempty WAL is refused before any
rollback-journal recovery. Other format checks inspect the recovered header, so successful
recovery can precede a format-specific refusal. If initial journal-directory synchronization
fails, the unchanged database and synced rollback journal are retained for recovery after the
filesystem issue is resolved; filesystems without directory synchronization are unsupported.

The rollback journal can approach the original file size, plus per-page record headers.
Peak database-plus-journal disk usage can approach twice the original size; write I/O includes
both the journal and replacement database image. Reserve disk space accordingly.

Repacking scans and rewrites the complete database. It owns one input image and builds
one contiguous output image; encoded records/cells for the largest tree are also materialized.
Memory depends on row shape/count and is not hard-capped. A local 2.01 GiB live-BLOB
derivative used about 6.04 GiB peak RSS; its mostly deleted counterpart used about 2.06 GiB.

WebAssembly uses `/vsimem/` paths or the bytes API. A bytes input must be a self-contained,
recovered/checkpointed image; external journal/WAL files are not part of it.

## Parquet metadata files

`terrio parquet-create-metadata part-0.parquet part-1.parquet --output _metadata --json`
creates a metadata-only file referencing the explicitly supplied partitions in input order.
Inputs may repeat, including aliases of the same physical file: each occurrence contributes
its row groups and rows again. Supply each partition once for a deduplicated catalog.
`--overwrite` replaces an existing output; direct inputs and externally referenced column
files are protected. The CLI command also supplies the `parquet-create-metadata` MCP tool.

Input schemas and Arrow field metadata must agree. GeoParquet coordinate systems, encodings
and column definitions must agree; bounds and geometry types are merged. A missing bound
omits that column's aggregate bound, and an unknown geometry type keeps the aggregate type
unknown. Mixed 2D/3D bounds and antimeridian-wrapped bounds omit the optional aggregate
bound rather than inventing Z values or an incorrect Cartesian extent. Other file
metadata is retained only when identical across inputs; JSON reports
`omitted_metadata_keys`, file/row-group counts, rows and encoded output bytes. Arrow schema
metadata is regenerated to carry the merged GeoParquet metadata.
The levels of detail of a Cloud Optimized GeoParquet (`geo.lod`) number the row groups of their own file:
they are neither compared nor written.

The operation reads headers and footers without decoding data pages and does not validate
page integrity. Footer buffers grow with bytes received; complete footers and their
decoded metadata are materialized, so memory scales with metadata size. Input and
output must share a filesystem namespace (native, `/vsimem/`,
or one writable S3/Azure namespace) so column paths remain relative. Query-bearing source
URLs cannot be persisted as partition references. Archive inputs cannot target another
filesystem. Native symbolic-link outputs are refused. This command does not discover
partitions or change the existing `partition` command's output behavior.

Column `file_path` values are logical relative paths. URL transport paths are decoded
once when deriving them and encoded once when resolving them; spaces and literal percent
characters remain distinct. Object-store keys retain their logical spelling.

Parquet page indexes remain in the referenced partition files. The metadata file retains
column/offset-index locations relative to each column's `file_path`, just as it retains the
column data-page locations; it does not copy those payloads into `_metadata`.

## Native multidimensional arrays

See [Native multidimensional arrays](multidim.md) for scientific groups, named dimensions,
lazy coordinate arrays, time/depth slicing, transposition and netCDF/Zarr numeric snapshots.

## Multidimensional mosaics

`terrio mdmosaic INPUT... OUTPUT [--array PATH_OR_NAME]` combines numeric
scientific arrays on their indexing-variable coordinates. Repeat `--array` to
select multiple arrays; by default, all arrays with at least two dimensions
are selected. Sources can be netCDF/HDF5 files or local/remote Zarr stores.
The output must be a new `.nc` (netCDF-4) file or `.zarr` (Zarr v2) store.
The command is also exposed as the `mdmosaic` MCP tool.

Sources contributing to an array must agree on its full path, numeric type,
nodata, packing scale/offset, units and dimension names/order. Dimensions that
change across inputs need a finite, numeric, one-dimensional indexing variable.
Unindexed dimensions, including CF bounds axes, are retained positionally and
must keep the same size across inputs. Regular axes must share spacing and grid
alignment; disjoint irregular ranges and axes made entirely of irregular singleton time slices are
also supported. Last input wins overlaps, including nodata pixels. Gaps on
regular grids, or missing combinations of coordinates across axes, are filled
with `_FillValue`, falling back to a scalar CF `missing_value`, or raw zero
if neither is declared. An array-valued `missing_value` is retained as metadata
but does not select a unique gap fill value.

The shared Rust `multidim::mosaic` creates lazy array handles: it reads coordinate
one-dimensional indexing variables to plan the mosaic but fetches data only for intersecting hyperslabs.
Python `mosaic_multidim(sources, dst=None, arrays=None)` and JavaScript
`mosaicMultidim(sources, {arrays})` expose the same engine. Numeric values retain
their native types, including Int64/UInt64 precision. Input handles may be closed
after construction; mosaic views keep their sources alive. Native numeric netCDF
snapshots and Zarr snapshots copy bounded source windows. Compound-attribute
netCDF snapshots, explicit byte exports and WASM serialization use the buffered encoder.

Selected arrays automatically retain their auxiliary coordinates, CF bounds and scalar
CRS definitions. Auxiliary coordinates and bounds must resolve to the same array paths
across contributors; equivalent scalar CRS aliases can use different paths when their
metadata agrees. Conflicting definitions and missing dependencies are rejected. Extended
grid-mapping coordinate tuples retain their declared order. Auxiliary payloads stay lazy.
Reference attributes keep unambiguous local names and use explicit paths when merged
groups would otherwise rebind them. GDAL 3.13.3 automatic coordinate discovery does not
resolve absolute coordinate names; those cross-group arrays/attributes remain readable,
and Terrio resolves them according to CF group scoping.

Terrio retains source group paths and metadata; GDAL places explicitly selected
nested arrays at the root. It also retains integer coordinate types rather than
GDAL's synthesized Float64 coordinates. Float32 indexing variables use their
native precision when recognizing regular grids and placing tiles; gap cells
are retained. Off-grid origins beyond that precision allowance are rejected;
the allowance is capped at 0.001 grid cells. This can reject mathematically regular
Float32 coordinates when large origins or wide tile separation amplify rounding
beyond that cap (including 40 + index × 0.1 at 900-cell separation, also rejected
by GDAL 3.13.3). Such inputs require higher-precision coordinates before mosaicking. Per-tile `actual_range` metadata on coordinates and data arrays may differ and is removed from the mosaic. Coordinate `comment`, `history`, `long_name`, `source` and `references` may differ; the first input supplies them. Other coordinate attributes, including validity limits, units and calendar, must match to preserve their interpretation. Source chunk shapes and other compatible descriptive metadata are inherited from the first input. Full-array reads materialize the requested data. Native numeric netCDF snapshots and Zarr output copy bounded source windows; compound-attribute netCDF snapshots and explicit byte exports retain the buffered encoder. Extended scalar CF `grid_mapping` clauses are retained; unresolved mapping references are rejected. Irregular axes are sorted with
equal coordinates deduplicated in either direction.

Coordinate planning checks the actual in-memory element width before reading
coordinates or allocating generated grids. Combined input coordinate storage per
axis and each generated coordinate buffer are limited to 256 MiB. This is not a
cap on data-array size: views remain lazy, and native numeric netCDF snapshots and
Zarr writes iterate chunks. Compound-attribute netCDF snapshots, explicit byte exports
and WASM serialization materialize arrays and encoded output. String/compound arrays, serialized multidimensional VRT output,
creation/open options, automatic glob/list-file expansion and replacement of
existing outputs are outside this supported subset. Output replacement is refused
before writing. Descending axes work directly in Terrio; comparisons normalize
GDAL 3.13.3 inputs because its descending-axis VRT size/offset computation can
produce invalid dimensions, then restore the coordinate order for comparison.

A singleton mixed with a regular multidimensional series must align to that
series; off-grid mixed slices are rejected, as in GDAL 3.13.3. Data-array
`valid_range`, `valid_min`, `valid_max`, `missing_value`, `grid_mapping` and
`_Unsigned` must agree across contributing inputs, in addition to scale,
offset, units and nodata. Numeric integer/float metadata compares by value.

An array present in only some inputs is retained; regions belonging to other
inputs use that array's nodata value, or zero when it has none.

## grid

```sh
terrio grid INPUT OUTPUT --tr RES [--stat min,max,mean,idw,count,stdev|all] [--dim z]
            [--radius R] [--power P] [--window-size N] [--bin] [--te XMIN YMIN XMAX YMAX]
            [--class ...] [--returns ...] [--bounds ...]
```

Grids a point cloud into a raster as PDAL's `writers.gdal` does: a DSM with `--stat max`, a DTM
with `--class 2 --stat idw`, a density map with `--stat count --bin`. See
[Point Clouds](point-clouds.md). For vector points, see [vector-grid](#vector-grid).

## Pipelines

`terrio pipeline` composes raster and vector operations through the shared Rust
`terrio::ops::pipeline::Pipeline` engine. Separate steps with `!`; quote SQL
expressions and paths with spaces for your shell:

```sh
terrio pipeline read counties.geojson ! filter --where 'population > 10000' ! select name,population,_ogr_geometry_ ! write selected.gpkg
terrio pipeline read image.tif ! clip --bbox 2,2,8,8 ! select 1 ! resize --size 256,256 ! write subset.tif
terrio pipeline --save subset.gdalg.json read image.tif ! select 1
terrio pipeline --load subset.gdalg.json --output subset.tif
```

Global options (`--load`, `--save`, `--output`, `--input-kind`, `--overwrite`)
precede the steps. The input kind can be `auto`, `raster` or `vector`.
`read` must be first and `write`, when supplied, must be last. Supported
intermediate steps are `filter`, `select`, `clip`, `reproject`, `resize`,
`set-type`, `buffer`, `simplify`, `segmentize`, `swap-xy`, `dissolve`,
`as-features`, `rasterize` and `materialize`. Unknown steps and options are
rejected. `set-type` requires `--output-data-type`.

| Step | Supported arguments and options |
|---|---|
| `read` | Input path or alias, optionally `--input`; repeatable vector `--layer` selectors |
| `filter` | Vector `--where` expression and/or `--bbox xmin,ymin,xmax,ymax` spatial selection |
| `select` | Comma-separated positional fields/bands, `--fields`, or repeatable `--band`; raster bands are one-based |
| `clip` | Required `--bbox xmin,ymin,xmax,ymax`, in the current dataset CRS |
| `reproject` | Required `--output-crs`; raster-only `--size width,height`, `--resolution x,y`, `--resampling` |
| `resize` | Raster `--size width,height` (pixels or percentages) or `--resolution x,y`; optional `--resampling` |
| `set-type` | Required raster `--output-data-type` |
| `buffer` | Vector distance, positional or `--distance`; `--quadrant-segments` defaults to 8 |
| `simplify`, `segmentize` | Vector tolerance (`--tolerance`) or maximum length (`--max-length`), also accepted positionally |
| `swap-xy`, `dissolve` | Vector operations with no additional options |
| `as-features` | Raster `--geometry-type`, `--skip-nodata`, `--include-xy`, `--include-row-col`, `--output-layer` |
| `rasterize` | Required `--size` or `--resolution`; `--extent`, repeatable `--burn`, `--attribute-name`, `--all-touched`, `--output-data-type`, `--nodata` |
| `write` | Destination, positional or `--output`; `--format`, `--overwrite`, native-vector `--append`, vector `--output-layer` |
| `materialize` | No options for an in-memory snapshot; optional `--output` with the write options above for a named checkpoint |

`--size` and `--resolution` are mutually exclusive. Resampling names use the
shared raster resamplers. Unknown options are rejected rather than forwarded to
an external GDAL executable. Python and JavaScript use these same step strings
and validation rules; JavaScript encodes named outputs to bytes instead of
writing native files.

Raster reads, numeric band selection and north-up bounding-box clips retain lazy
window and overview access. Vector layers and transformed raster results reside
in memory. `materialize` takes an in-memory snapshot; add `--output checkpoint.tif`
(or a vector destination) to request a persisted checkpoint. There are no implicit
serialized intermediate datasets. Existing destinations require `--overwrite`;
destination collisions, format availability and overwrite policy are checked before
any checkpoint or final output is written.

`.gdalg.json` definitions use `type: gdal_streamed_alg` and `command_line`.
Saving omits the final write and does not evaluate the source. CLI saves resolve
input paths to absolute paths; imported relative paths resolve against the
saved definition unless `relative_paths_relative_to_this_file` is false.
Nested saved pipelines are limited to 16 levels. Definitions execute supported
Terrio operations directly and never invoke a shell or external program.
Loading discards embedded `write` destinations and converts named `materialize`
checkpoints to in-memory snapshots. Choose a destination with `--output`.
This also applies when re-saving a loaded definition with `--save`: saved
checkpoints become in-memory snapshots unless `--allow-saved-outputs` is enabled.
`--overwrite` alone does not restore a discarded destination; provide `--output`
or explicitly trust the loaded destinations with `--allow-saved-outputs`.
For a definition you explicitly trust, `--allow-saved-outputs` retains its saved
destinations, including overwrite and append options. In that mode `--output`
replaces the terminal destination while retaining trusted checkpoints. Rust callers
select `SavedOutputPolicy::Allow` with `Pipeline::from_gdalg_with_output_policy`
or `Pipeline::open_with_output_policy`; ordinary `from_gdalg` and `open` discard
saved destinations. Explicit command strings retain their requested outputs.

This is a linear pipeline implementation. It does not expose every option of
GDAL's individual steps. Raster bounding-box clips must fit inside a north-up
source; use reprojection before resizing rotated grids. Complex raster band/crop
views are unsupported. Mixed pipelines can use `as-features` and `rasterize` to
change dataset family. Raster resize samples the pixel and validity planes
independently; reprojection excludes masked pixels from interpolation.

Vector `select` includes only the listed fields. Include `_ogr_geometry_` to retain
geometry and its CRS; selecting attributes alone produces a nonspatial table.

Pipeline `dissolve` unions components within each feature, nodes intersecting
lines and merges degree-two line chains; it preserves rows and attributes.
The standalone `terrio dissolve` groups polygon features across a layer instead.
Constructed dissolve geometry is XY. Reprojection uses the source validity mask
when sampling but, like GDAL's default reproject step, does not emit a physical
output mask. Resize retains a separately sampled validity plane.

Grid-changing and type-conversion steps clear derived `STATISTICS_*` metadata.
Descriptive dataset items (but not a GeoTIFF's `TIFFTAG_*`, nor a reprojected
source's `*_prj_text`), and descriptive band metadata, scale, offset and units,
are retained. GDAL 3.13.3's clip/resize/type steps can omit a unit string; Terrio
retains the source unit.

Python's `input_kind` keyword and JavaScript's `inputKind` option accept
`"auto"`, `"raster"`, or `"vector"`. These override a family prefix in the
command string. Plain `materialize` steps interoperate in
saved GDALG definitions. GDAL 3.13.3 requires its
`GDAL_ALGORITHM_ALLOW_WRITES_IN_STREAM=YES` configuration option when opening a
definition with a named checkpoint, because opening that stream writes the
checkpoint file.

Native masked COG output currently reads the final raster and mask into memory
before encoding; the COG row writer cannot stream that mask. This is separate
from lazy input/view reads and from the streaming unmasked COG path. Byte exports
also encode a complete in-memory dataset.

Vector output uses the native writer's feature-ID policy. GeoPackage output
assigns sequential IDs when the schema has no explicit `fid` field; GDAL can
retain source IDs instead. The pipeline conformance suite identifies this
discrete writer-policy difference in its case details and checks the native
sequence independently. Source identifiers needed as data should be retained in
an ordinary attribute field. Writer option parity is not yet implemented. It is outside
GDAL parity round 2 ([#288](https://github.com/opengeos/terrio/issues/288)) and is an open
item of the [roadmap](https://github.com/opengeos/terrio/blob/main/ROADMAP.md).

A saved definition used as a nested `read` input contributes its evaluated dataset;
its checkpoint and write artifacts are discarded. Execute a definition directly
with `--load --allow-saved-outputs` to request its own named checkpoints. Output preflight checks are
completed before writing, but multi-file writes are not transactional: an
encoding or I/O failure can leave earlier outputs in place. CLI runs without
`write`, `--output`, or `--save` print a dataset summary without saving a file.
Resize requires a north-up grid; reproject south-up, flipped or rotated grids first.
Detached in-memory vector results report the GeoJSON memory-container driver;
this value does not retain the source file driver's provenance.

`relative_paths_relative_to_this_file` applies to input paths only. Named
checkpoint and final output paths resolve against the caller's working directory.
Executing a definition directly with `--load` discards saved destinations and their
write options unless `--allow-saved-outputs` is enabled. The opt-in trusts saved
writes, including explicit `--overwrite`. Nested `read` definitions continue to discard writes.

Each Python/JavaScript `dataset` property access creates an independent wrapper;
vector features are copied on each access and at write/checkpoint snapshots. Keep
and reuse one returned dataset when repeated access is needed. Native in-place
raster output also snapshots the returned dataset and write artifact independently,
which can read the source twice. High-degree line dissolve remains quadratic;
its segment-neighborhood indexes are rebuilt per segment.

A standalone `!` token is reserved as a step separator even when quoted; use
`./!` to name a file literally called `!`. Raster bounding boxes round to source
pixel windows; a box that rounds to an empty window is rejected.

## mcp

```sh
terrio mcp
```

Serves the other commands to AI agents (Claude Code, Claude Desktop, Cursor, VS Code) as a Model
Context Protocol server over standard input and output. See [AI Agents](mcp.md).

## ui

```sh
terrio ui                 # opens your browser
terrio ui --port 8080 --no-open
```

![The terrio ui page: a searchable list of commands beside the form for terrio info, with the equivalent command line and the output of a run on a remote GeoTIFF](assets/terrio-ui.webp)

Serves a page with a form for every command, generated from the
[command catalog](#machine-readable-command-catalog), so it always matches this binary. Pick files
with the built-in file browser, which lists the disk of the computer running terrio: type the start of
a name to jump to it, and repeat a letter to step through the names that start with it. On Windows,
**Up** from the root of a drive or of a network share lists the drives. For the inputs that take
`@FILE` lists and wildcards (those of `mosaic`, `warp`, `concat`, `raster-index` and others; see
[Commands](#commands)), **Add matching files** adds every file of the listed folder that matches a
pattern, such as `*.tif`, as one `folder/*.tif` line that the command expands when it runs; the
browser shows how many files match. The page shows
the equivalent command line, quoted for a POSIX shell, to copy into a script. Relative paths are
taken from the directory `terrio ui` started in. **Cancel**, or closing the tab, stops a running command, which can leave a
partial output file; Ctrl-C stops the server. This works through both the `terrio` binary and the
Python package's `terrio` command.

Option | Description
--- | ---
`--port` | Port on 127.0.0.1; by default a free one
`--no-open` | Print the address without opening a browser

The `preview` form shows the image it draws below the command's output, and its **Open map**
button opens the dataset in a [map](#view) in a new tab, drawn with the form's `--bands`,
`--colormap`, `--stretch`, `--layer` and `--attribute`; the size options do not apply to a map.

The server runs commands with your permissions, including those that overwrite or delete files, so
it listens on the loopback interface only and each API request must carry a random token, which is
part of the printed address: treat the address as a password. Browser launchers receive a private
HTML redirect file's path, so the token stays out of process arguments. On Unix, the file has
permissions 0600 inside a 0700 temporary directory. Sandboxed browsers, including some Snap
packages, may be unable to read it; paste the printed address manually if automatic opening
fails, or use `--no-open`. The same launch behavior applies to `terrio view`.
The server runs until process termination and has no graceful shutdown. Each successful browser
launch leaves a private `terrio-ui-*` directory in the system temporary directory when the server
stops, including with Ctrl-C. Its token expires when the server stops; remove the directory afterward.
To use it on another computer, forward the
port (`ssh -L 8080:127.0.0.1:8080 host`, then `terrio ui --port 8080 --no-open` on the host).

As with [MCP tools](#mcp), a run returns up to 100,000 bytes of output when the command ends, a
non-zero status for a query's result (`compare`, `pixel-info`) is not a failure, and `@FILE` lists
are refused: enter the paths one per line instead, or a wildcard line such as `tiles/*.tif`, which
the command expands. To try terrio without installing it, see the
[Playground](playground.md).

## preview

```sh
terrio preview dem.tif                                   # in the terminal
terrio preview dem.tif -o dem.png -c terrain -s p2,p98
terrio preview https://example.com/scene.tif -o rgb.png -b 4,3,2 --width 1024
terrio preview countries.gpkg -o population.png -a POP_EST -c viridis
terrio preview dem.tif -o - | other-program              # PNG bytes on standard output
```

Draws a raster or vector dataset as an RGBA PNG, or in the terminal when there is no `-o`. A raster
is read from its coarsest overview that still has the pixels the image needs; without a fitting
overview, a level of more than 4 million pixels (4,194,304) is read by its sampled rows, those in
one row of the file's blocks together, so each block is read and decoded once. A preview of a large
remote COG therefore transfers a small part of it: 400 pixels across from a 51.5 MB 3612 x 3612
Float32 COG with three overviews took 720,896 bytes in two GETs; the default 1024 pixels read its
1806 x 1806 overview, 10.1 MB.

Pixels are drawn in the raster's own grid, without reprojecting or applying a rotation in its
geotransform. Shrinking averages the valid pixels under each output pixel, weighted by alpha when
there is an alpha band (paletted rasters take the nearest one); a level read by sampled rows takes
the nearest pixel instead. Images have at most 16,777,216 pixels (4096 x 4096), and up to 16,384 on
a side. Nodata, masked pixels and an alpha band of 0 are transparent. An alpha band is opaque at
GDAL's warper maximum (`SRC_ALPHA_MAX`): 2^NBITS - 1 for packed samples, 65535 for UInt16, 32767
for Int16 and 255 for every other type, floating point included, so a Float32 alpha of 0 to 1 is
drawn almost transparent, as GDAL 3.13 warps it. Vector layers are burned with `rasterize`'s burner
(every pixel a feature touches), north up, in one color or by a numeric field's values; points are
drawn three pixels wide. A map view indexes the features once, so that each tile burns only the
features near it. A raster wider than 4,194,304 pixels with no overview to read from is refused:
build overviews first. Without overviews, a preview reads every row of blocks its sampled rows fall
in, which for most sizes is the whole level: a 16.8 MB 4000 x 4000 Byte GeoTIFF in 256-pixel tiles
drawn 240 pixels wide took 16 GETs, one a row of tiles, and its whole size, so build overviews for
remote previews.

Without `--bands`, the red, green and blue bands are drawn when the color interpretation names
them, else the first three bands of a Byte raster without a palette, else band 1, through the
raster's own palette when it has one. Color interpretations are the file's, overridden by those of
a local `.aux.xml` sidecar (its `ColorInterp`, an `Alpha` band for example), as GDAL reads them.
`--stretch auto` draws Byte red, green and blue as stored and stretches everything else from its
2nd to its 98th percentile, measured on the pixels drawn.

Option | Description
--- | ---
`-o`, `--output` | PNG file, or `-` for its bytes on standard output; without it, draw in the terminal
`--overwrite` | Replace an existing output file
`--width`, `--height` | Image size; with one of them the other keeps the aspect ratio
`--max-size` | Longest side when no size is given (1024); images are not enlarged to reach it
`-b`, `--bands` | One band, or three as red,green,blue
`-c`, `--colormap` | `gray`, `viridis`, `magma`, `inferno`, `plasma`, `terrain`, `rdbu` or `rdylgn`; `_r` reverses
`-s`, `--stretch` | `auto`, `minmax`, `pLOW,pHIGH` (percentiles) or `LOW,HIGH` (values as stored, before a band's scale and offset); `minmax` and percentiles are measured on the drawn pixels, so a shrunk image's averaging can narrow them
`-l`, `--layer` | Vector: draw this layer (repeatable); by default all, which must share a CRS
`-a`, `--attribute` | Vector: color features by this numeric field (viridis unless `-c`); the stretch is measured on the features' values
`--display` | `auto`, `kitty`, `iterm`, `sixel` or `blocks`; refused with `-o`

In the terminal, `auto` picks Kitty's graphics protocol in Kitty and Ghostty, iTerm2 inline images
in iTerm2 and WezTerm, sixels where `TERM` names foot, mlterm or sixel, and otherwise colored
Unicode half blocks, two pixels to a character cell, as wide as the terminal. Inside tmux or
screen, which do not pass graphics on without configuration, it is half blocks. With `auto`, a
standard output that is not a terminal is refused rather than filled with escape codes; name a
`--display` to write them anyway. `-o -` is refused when standard output is a terminal. Sixels use a fixed palette of 216 colors.

Through [MCP](mcp.md), a preview's result carries the PNG as image content, so that an agent sees
it. Without `-o` the PNG goes to a private temporary directory, removed after the call; `-o -` is
refused there. Images over 8 MiB are not attached.

The colormap stops are sampled from matplotlib's viridis, magma, inferno and plasma (CC0) and
ColorBrewer's RdBu and RdYlGn (Apache-2.0); see `NOTICE`.

## view

```sh
terrio view dem.tif -c terrain
terrio view https://example.com/scene.tif -b 4,3,2 --port 8080 --no-open
terrio view parcels.gpkg -a value
```

Serves a map of one dataset on 127.0.0.1 and opens it in your browser: drag or use the arrow keys
to pan, scroll or press `+` and `-` to zoom, and `0` to fit. Tiles of 256 screen pixels are drawn
on request from the overview each zoom level needs, with the [preview](#preview) code, so large and
remote datasets stay quick. Colors stay the same across tiles: a stretch is measured once, on a
sample of up to 512 pixels across. The footer shows the column, row and coordinates under the
pointer.

The map shows the data alone, in the raster's own grid (a vector dataset's CRS, north up), with no
basemap, so it works offline and for any CRS. The page and its script are built into terrio; it
loads nothing from elsewhere. As with [`terrio ui`](#ui), the server listens on the loopback
interface only and every tile request needs the session's random token; unlike it, it serves the
map alone, not the forms that run commands. Tiles are drawn one at a time, since they share one
reader of the dataset. A vector tile burns the features that touch it, found through a grid index
built once a view; features spanning more than 64 of its cells are checked for every tile. It takes
the `preview`
options `--bands`, `--colormap`, `--stretch`, `--layer` and `--attribute`, plus:

Option | Description
--- | ---
`--port` | Port on 127.0.0.1; by default a free one
`--no-open` | Print the address without opening a browser

## Machine-readable command catalog

`terrio --json-usage` prints a versioned JSON catalog of every exposed command,
including nested commands such as `vsi sozip create`, `lineref create` and
`filter smrf`. Use `terrio warp --json-usage` or `terrio vsi sync --json-usage`
for one command and its descendants. Required dataset arguments may be omitted;
metadata requests open no datasets or output files. The Python package supports
identical requests with `python -m terrio`.

The payload has `schema_version: "0.1.71"`, `unstable: true`, the program/version,
and a recursive `command` object. Each command records its canonical name/path,
aliases, description, `writes_output` (`never`, `optional`, or `always`; explicit on
leaf commands and derived bottom-up for parent commands—`never` when every leaf is
`never`, `always` when every leaf is `always`, and `optional` otherwise), arguments
and subcommands. Arguments include flags and
aliases, positional index, type, raw default tokens, choices, required status,
per-occurrence `num_args` bounds, action, hidden status, delimiter and value names. An unbounded
maximum is `null`. `num_args` counts the values of one occurrence, not the total
across repeats. `repeatable` is `true` only when clap accepts the option more than
once (`append` and `count` actions); `set`, `set_true` and `set_false` options are
not repeatable in clap terms, and a second occurrence is an error. For positional
arguments (such as `warp`'s `paths`), `repeatable: true` reflects variadic operand
collection via clap's `append` action. terrio sets
neither `args_override_self` nor `overrides_with`, so no option is made repeatable
by an override. Options that take several values in one occurrence (`--tr`, `--te`,
`--ts`, `--srcwin`, `--projwin`, `--scale`, `--bounds` and the like) are `set` options,
so `warp --tr 0.02 0.02 --tr 0.05 0.05` is an error rather than a silently ignored
second pair, and the catalog reports them as `repeatable: false`. Options that take one
value per occurrence, such as `--co KEY=VALUE` or `-b`, remain repeatable.
Types are `string`, `integer`, `number`, `boolean`, `path` or
`unknown`; dataset locations represented as strings are tagged as paths. Custom
parsers whose result type is not recognized report `unknown`.

`conflicts_with` lists the `name` values (clap argument ids) of the other arguments
of the same command that clap rejects together with this one, including arguments
mutually exclusive through an exclusive argument group (such as `vector-clip`'s
`bbox`, `geometry` and `like`). Match it against `name`, not `long`: the two differ
for many flags (`name` `dst_crs`, `long` `dst-crs`). Each declared pair is listed on
both sides, so `rasterize` `tr` and `ts` each name the other.
Known limits: `requires` is not reported, because clap 4.6 exposes no public
accessor for it, and a hand-written table would drift from the clap definitions
(deferred until clap exposes an accessor or a dedicated relation tracker is added).
Predicate requirements (such as `viewshed`'s `required_if_eq_any`) and conditional
rules (`requires_if`) are also not reported. Relations are descriptive only, and
parsing rules do not change.

The [v0.1 JSON Schema](https://github.com/opengeos/terrio/blob/main/schemas/cli-usage-v0.1.schema.json)
describes the payload (the schema file retains the `v0.1` name across the `0.1.x` series).
This initial schema is unstable: consumers should check
`schema_version`. `required` describes unconditional clap requirements; conditional
requirements, mutation/idempotency rules and pipeline-step semantics
are outside this version. Choices list only those registered in clap; additional
numeric ranges and runtime parser constraints remain enforced by the CLI. The catalog includes accepted hidden options, including `--json-usage` itself and
`calc` compatibility flags, even when ordinary `--help` omits them.

The catalog shares the MCP command tree and excludes
`mcp`, `ui`, `view` and the generated `help` subcommand; MCP tool arguments remain `args: string[]`.

Clap distinguishes the metadata flag from literal values. For example,
`terrio info -- --json-usage` treats `--json-usage` as the dataset name, and
`--srcnodata --json-usage` treats it as the nodata argument's value. For the
pipeline's trailing expression, put the metadata flag before expression tokens.

### Catalog stability policy

- The catalog is versioned by `schema_version`.
- The canonical digest (`CATALOG_SHA256` in `crates/terrio-cli/tests/usage_golden.rs`)
  guards the full catalog, including arguments, subcommands, and help descriptions
  (excluding only the top-level package `version`).
- Every change to catalog contents or structure bumps the patch version (`0.1.x`),
  and unreleased catalog changes share the next patch version until merged to `main`.
- The `usage_golden` test fails on any catalog change without an updated digest in
  the same commit. Required CI also compares the version and recorded digest with
  the pull request's protected base commit, rejecting a digest-only update. Because the
  digest is computed from sorted canonical JSON, the repository holds no generated catalog file.

## OGC API Features

`OAPIF:https://service/collections` opens a read-only OGC API Features catalog,
a collection URL or an items URL. The explicit prefix avoids probing ordinary
HTTP files. `info` and layer listing read collection metadata without fetching
features; unknown counts and schemas remain unknown until a data read.

```sh
terrio info OAPIF:https://demo.pygeoapi.io/master/collections/lakes --json
terrio convert OAPIF:https://demo.pygeoapi.io/master/collections/lakes lakes.gpkg --limit 4 --oo PAGE_SIZE=3
```

The same commands are available through MCP. `--layer` selects collections and
`--spat` sends a bounding box. Plain conversion limits stop paging early; with
SQL or attribute filters, the limit is applied after local filtering. `--spat`
also disables source-limit pushdown: combining it with `--limit` does not bound
network paging, and the reader can consume the entire bbox match set before
applying the final limit. Open
options include `PAGE_SIZE` (1000), `DATETIME`, `CRS`, `PREFERRED_CRS`,
`SERVER_FEATURE_AXIS_ORDER=AUTHORITY_COMPLIANT|GIS_FRIENDLY`, `IGNORE_SCHEMA=YES`,
and `URL` for a bare `OAPIF:` name. `CRS` must be advertised; `PREFERRED_CRS`
falls back to storage CRS or CRS84. Output coordinates use GIS X/Y order;
server bounding boxes from API options follow the selected CRS axis order. URL
`bbox` and `bbox-crs` values are passed through in server order (CRS84 by default
when `bbox-crs` is absent); they are not interpreted as API X/Y bounds. Terrio
recognizes these URL option names case-insensitively and sends canonical names.

Reads follow same-origin relative next links and reject cycles, repeated feature
IDs and external schema references. A missing next page is detected only when
`numberMatched` exceeds the number read; without that count, a final page with no
next link ends the read. Native HTTP follows only
same-origin redirects. Limits are `OAPIF_MAX_PAGES` (10000),
`OAPIF_MAX_VECTOR_BYTES` (1 GiB conservative cumulative work budget), and
16 MiB per response, further bounded by the HTTP JSON size setting.
The aggregate budget charges all response bytes across all collections at 32×,
even after decoding, plus retained typed cells. It is not a current-heap limit;
the default therefore allows at most about 32 MiB of cumulative response bodies.
`OAPIF_MAX_FEATURES` and `OAPIF_SKIP_FEATURES` set the per-collection range.

JSON Schema scalar types are honored, including absent nullable fields. Without
a usable JSON schema, fields are inferred across all fetched pages. Nested
objects/arrays remain JSON text rather than GDAL's flattened fields; a schema
string without a date format remains text. XML schema, external JSON references,
CQL/filter languages, transactions and streaming feature iteration are outside
this reader's scope. Pages are accumulated within the allocation budget.

Signed numeric source IDs, or string IDs that conflict with a source `id`
property, are preserved as serialized JSON in `_oapif_id` text (with an extra leading underscore
if that field already exists); generated unsigned FIDs then follow row order.

Non-null values incompatible with an advertised scalar type fail explicitly,
including empty-string dates. Use `IGNORE_SCHEMA=YES` to infer types from the
source values instead. Schema fetch or parse failures also fail the read;
`IGNORE_SCHEMA=YES` bypasses schema discovery. Schemas without property definitions fall back to inference.
OAPIF-specific open options are rejected on other vector sources, even when their
value equals the default.

`URL` supplies a bare `OAPIF:` only for APIs accepting open options (such as
`open_vector` and conversion). Metadata-only `info` and layer listing require
the complete prefixed service URL. Mixed numeric/string source IDs are preserved
as serialized JSON in `_oapif_id` text, retaining the distinction between `1`
and `"1"`.

Metadata discovery retains collections whose CRS cannot be read, reporting their
CRS as unknown. A CRS error is returned when that collection is selected for
feature reading. Synthetic `_oapif_id` values always contain serialized JSON;
null or absent identifiers remain null. A schema's nested `properties` map is
unwrapped only when its `type` field explicitly identifies a GeoJSON Feature.

CRS references supplied by a service are parsed as literal definitions, without
opening local files named by that metadata. Explicit caller CRS options retain
the normal user-input parser.

OAPIF items URLs honor `offset` and use URL `crs` as an explicit CRS selector;
combining URL `crs` with `CRS`/`PREFERRED_CRS` options is rejected. Paging preserves
active bbox/datetime/CRS selectors when next links omit them.

OAPIF metadata extents that cross the antimeridian are reported as unknown.
A zero-feature range returns empty layers without schema or item requests.

When string feature identifiers coexist with a source or schema `id` field,
the identifiers use `_oapif_id` so source `id` values and nulls remain intact.
Empty pages with advancing next links are followed within the same page budget.
