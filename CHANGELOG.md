# Changelog

## 0.16.1 (2026-12-29)

A patch release with a security fix. Upgrading is recommended for anyone who opens URLs or writes to
S3-compatible services they do not control.

### Security

- An error that quotes a service's reply (a refused write, copy or deletion, an OGC API Features or
  STAC request) takes time and memory that do not depend on the reply's length, or on how often it
  repeats the request's own names. Since 0.14.2, a hostile service could answer with a reply that
  kept a CPU core busy for minutes and used gigabytes of memory: a 1 MiB reply took 26 s, and takes
  0.05 s now. Where the names are too many to look for, the reply is shown as `<redacted>` instead
  of being quoted, and the message of a failed batched deletion is cut to 4096 bytes (#2460).

### Features

- `Transformer::best_operation_grids_3d_at` in `terrio-crs` lists the grids a height conversion
  needs at a point, those of geoid models and missing ones included, so that an application can
  download them (#2451).
- `--ili2db` imports an INTERLIS model whose class extends an abstract class of an imported model, in
  the layout `ili2gpkg` 5.3.1 writes: the abstract classes have no table, and their attributes are
  columns of the extending class's table. It stopped with `not supported yet` before. An abstract
  topic may also have abstract classes that no concrete class extends (#2454).

### Fixes

- `transform_3d` between ellipsoidal heights and a vertical CRS with geoid models on several
  geographic CRSs (NAVD88) uses the most accurate operation, as PROJ does, rather than the first
  model listed: with several US geoid grids present, heights and positions were up to about 1 m from
  PROJ's (#2451).

### Other changes

- `CITATION.cff`, the README and the "How to Cite" page add Andrew Brown, Angel Luis Robles
  Fernández, William M. Katzenmeyer and José Gregorio Rincón Albarracín to the authors (#2456).
- The notebooks of `docs/notebooks` no longer hold saved outputs, which makes later source archives
  about 2 MB smaller (#2457).
- `terrio-crs` 0.6.1 adds `Transformer::best_operation_grids_3d_at` and fixes the choice of the geoid
  model (#2451).

## 0.16.0 (2026-12-28)

### Breaking changes

- **Behavior:** terrio reproduces GDAL 3.13 by default where GDAL 3.12 and 3.13 differ, instead of
  3.12. Bilinear and cubic warps that shrink the image use GDAL 3.13's cheaper rule, so they give
  other values. `TERRIO_GDAL_COMPAT=3.12`, `kernel_version="3.12"` on a warp, or `--kernel-version
  3.12` on `terrio warp` gives the earlier results. `terrio dem` keeps its own default, and
  `terrio.rio.env.GDALVersion.runtime()` returns the version terrio follows (#2150, #2169).
- **Breaking:** `zonal_stats` (Python), `zonalStats` (JavaScript) and `terrio zonal-stats` summarize
  every band of each raster when no bands are given, as `gdal raster zonal-stats` does. They took
  band 1 before. Give `bands=[1]`, `{bands: [1]}` or `--band 1` for the earlier result (#2373).
- **Breaking:** `dem` in Python and JavaScript refuses an option that the chosen product does not
  use, such as `azimuth=315` with `"slope"`, and Python's `warp` refuses a `wo` key it does not
  support. Both ignored them before; remove the option the error names. Python's `warp` also takes
  `wo={"CUTLINE_ALL_TOUCHED": "YES"}` (#2366).
- **Breaking (Python packaging):** Shapely moves from the `terrio[xarray]` extra to a new
  `terrio[zonal]` extra. Zonal statistics of cubes with Shapely geometries need `pip install
  "terrio[xarray,zonal]"` (#2174).
- **Breaking (Rust API):** `VrtBand` has new `scale` and `offset` fields, which code that builds one
  by hand has to set (#2400).
- **Behavior:** `to_raster` to a Zarr store keeps the array's dimension names (`band` or `time`,
  `y`, `x`), as xarray's `to_zarr` does, instead of GDAL's `Band`, `Y`, `X`; the coordinate arrays
  take the same names. A new Zarr creation option, `DIMENSION_NAMES`, sets them in Rust, the command
  line and Python; without it the Rust writer and the command line keep GDAL's names (#2095).
- **Behavior:** rasters built from arrays follow one nodata policy in Python (`Raster.from_array`),
  R (`tr_raster()`) and JavaScript (`rasterFromArray`). In Python and JavaScript a nodata value is
  declared only when you pass one, and NaN in float data is a pixel value unless you pass NaN. A
  value the data type cannot hold, such as -9999 for Byte, gives a warning, and the raster has no
  nodata value. On Float32 the nearest Float32 is declared, so that it matches the pixels. The Esri
  Binary Grid, DTED, PCRaster and GRASS ASCII writers no longer treat a cell as nodata when the
  raster declares no nodata value: valid cells of 0 or -9999 were lost. Esri Binary Grid, GRASS
  ASCII and Esri ASCII files that declare no nodata value are read without one, so their -9999 cells
  are valid. Voids in DTED files are now masked (#2337).
- **Behavior:** `terrio.mosaic(paths, dst)` to a lossless COG and `terrio.translate(path, dst)` to a
  lossless GeoTIFF or COG write a strip of rows at a time, the same bytes as the command line, and
  return a `Raster` opened lazily on `dst`, so `dst` has to stay in place while it is used. The
  output is no longer held whole: translating to a 32768² UInt16 COG takes 0.4 GB instead of 5.1 GB
  (#2089, #2099).
- **Behavior:** a clip template (`vector-clip --like`, Python's `clip_vector(like=)`, JavaScript's
  `vectorClip`) keeps only its areal features, as GDAL's does, and a self-intersecting or zero-area
  polygon is refused (#2172).
- **Breaking (R, experimental):** the R package's functions use terrio's own names instead of
  terra/sf-style ones: `tr_raster()`, `tr_vector()`, `tr_read()`, `tr_read_window()`, `tr_bounds()`,
  `tr_assign_crs()`, `tr_clip()`, `tr_write_raster()` and `tr_write_vector()`. `tr_read()` returns a
  rows × cols × bands array, and `tr_warp()` takes `cutline` and `crop_to_cutline`. The old names
  are removed without aliases (#2096).
- **Behavior:** `terrio translate` gives GDAL's pixel values when it resamples and changes the data
  type in one step (`-r` with `--ot`), and reads such outputs from overviews, so these outputs
  change. Before, valid pixels could become nodata, `mode` of floating-point rasters picked other
  values, `rms` of Byte and UInt16 rasters was rounded differently, and a small output of a large or
  remote raster was resampled from full resolution. Averaging a palette raster into another type,
  which was refused, gives the palette indices, as GDAL does (#2432).
- **Breaking (Rust API):** a build with `default-features = false` reads and writes the properties
  of each GeoJSON feature sorted by name; a layer's fields follow the order in which these sorted
  properties first appear across the features. Add the new `json-order` feature, on by default, to
  keep them in file order. The command line and the Python, JavaScript and R packages behave as
  before (#2434).

### Features

- terrio opens HDF4 and HDF-EOS2 rasters, including MODIS land products, on the desktop and in the
  browser. Before, they needed GDAL (#2414).
- A Rust program can use terrio for HDF4 files alone and stay small: `terrio::hdf4::open` and
  `open_bytes` open only these files, without linking every other driver. Without the `json-order`
  feature, terrio does not change the order of JSON keys in the rest of the program (#2434).
- `terrio spatial-join` (Python `spatial_join`, JavaScript `spatialJoin`, Rust `ops::spatial_join`)
  gives each feature of a layer the fields of the features of another layer that it intersects, lies
  within or contains, as GeoPandas' `sjoin`. Between files, the first layer is read and written a
  chunk at a time. To a GeoParquet file, the columns of both layers that come from GeoParquet keep
  their Arrow types and values, such as lists of embeddings: 100,000 points joined to patches with
  1,024 `Float32` values each take 3.2 s and 1.8 GB (#2367, #2369, #2381).
- `interlis-import --ili2db` covers much more of the layout `ili2gpkg` 5.3.1 writes: enumeration
  tables, its names for long, reserved or repeated identifiers, class hierarchies, associations,
  structures (also those declared outside a topic), geometry attributes, every model the file's
  header names and the models they import, classes and roles that refer to other topics and models,
  `DEPENDS ON` and `EXTENDS` of a topic of an imported model, and topics with `OID AS
  INTERLIS.UUIDOID`. It refused these models before. `T_ILI2DB_MODEL` also records the import of
  `INTERLIS`, and a model `ili2gpkg` itself does not return from is refused (#2094, #2098, #2113,
  #2177, #2195, #2236, #2244, #2265, #2285, #2385, #2396, #2405, #2416, #2424, #2429).
- `.terrio.to_raster(path, append_dim="band")` appends an array, a dask one block by block, to the
  bands of an existing local Zarr store, as xarray's `to_zarr(append_dim=...)` does. The array must
  cover the store's rows and columns with its data type, nodata, CRS, grid, scale and leading
  dimension; anything else is refused before a chunk is written. The new shape is written last, so a
  computation that fails leaves a store that reads as it did (#2088, #2093).
- `SpatialRef::vertical_axis` in Rust, and `terrio crs`, describe the vertical axis of a vertical or
  compound CRS: its name, EPSG code when known, direction, unit and metres per unit. A PROJ string
  beside a vertical WKT now defines the axis order, body and axes (#2084).
- `terrio-crs` 0.6.0 adds `SpatialRef::vertical_axis`, computes 44 more projections natively,
  carries the EPSG dataset v13.108, and fixes horizontal datum shifts between compound CRSs and Van
  der Grinten near its centre (#2084, #2219, #2264, #2277, #2382).
- `terrio.xarray`'s `interpolate_na` (`nearest`, `linear`, `cubic`) runs in Rust and no longer needs
  SciPy; `engine="scipy"` gives the previous behaviour. On regular grids the default engine can
  choose another of several equally near pixels, or another triangulation, than SciPy does, and
  `nearest` keeps the array's data type. The same operation is new for raster files: `terrio
  interpolate-na` (and its MCP tool), `terrio.interpolate_na`, JavaScript's `interpolateNa` and
  Rust's `ops::interpolate_na`. Its option `nan_missing` also fills NaN pixels when the nodata value
  is another number or there is none (#2174, #2199).
- New `terrio raster-clip` command (and MCP tool), Python `terrio.clip_raster()` and JavaScript
  `clipRaster()` clip a raster to a bbox, a geometry or a vector or raster template, as GDAL
  3.13.3's `gdal raster clip` does. A file is read lazily: only the window the clip needs is
  fetched. A source's dataset mask is kept in a GeoTIFF or COG, and other formats are refused.
  `warp` gains GDAL's `CUTLINE_ALL_TOUCHED`, as `cutlineAllTouched` in JavaScript (#2172, #2377,
  #2398).
- The experimental R package gains contours and rasterizing, `tr_to_crs()`, `tr_sample()`,
  `tr_fill_nodata()`, `tr_interpolate_na()`, lazy Zarr, NetCDF and HDF5 arrays, remote range reads,
  bytes in and out, COG validation, vector `open_options`, `snap` in `tr_clip()`, GeoParquet and
  Arrow/GeoArrow exchange, `wk` conversion, lossless `bit64` integers, `$` accessors, and the
  options of `dem`, `zonal_stats` and `warp` that Python has, with warps streamed to `dst`.
  `print()` shows the summary of `terrio info`, options are checked strictly, and the package builds
  from source on Windows with Rust 1.101 and Rtools45 (#2101, #2114, #2120, #2122, #2123, #2125,
  #2140, #2147, #2156, #2164, #2176, #2192, #2206, #2211, #2231, #2235, #2238, #2273, #2282, #2288,
  #2292, #2301, #2303, #2327, #2340).
- `interpolate_na` keeps the band's description, unit, scale and offset on every surface; they were
  dropped, so filled scaled values read in the wrong unit (#2211).
- Raster I/O preserves exact 64-bit signed and unsigned integer nodata values, such as
  `-9223372036854775806`, through GeoTIFF, COG, netCDF and Zarr, without masking valid pixels that
  round to the same `f64`. `RasterDataset::integer_nodata`, `band_integer_nodata` and
  `set_integer_nodata` expose the exact value in Rust (#2423).
- Cutlines in another CRS than the raster are densified before they are reprojected in `warp`, and a
  warp of one source reads only the cutline's window of it (#2207).
- Rust gains `terrio::arrow::layer_arrow_schema()`, `LayerBatches` and `LayerDecoder`, which give a
  layer's Arrow schema alone and stream its record batches. Empty native GeoArrow polygons are
  encoded and decoded correctly, also in GeoParquet (#2294).
- Python gains `Raster.assign_crs()`, `Raster.assign_band_descriptions()` and
  `Raster.band_descriptions` (#2298).
- Python and JavaScript expose `centroid`, `vertices`, `clean`, `overlay` and `sample`, as the
  command line does. Python's vector operations also keep the types of list fields (#2378).
- `terrio --json-usage` says of each command whether it writes an output (`writes_output`), lists
  the choices of more options, and gives every argument a type. The MCP server's `readOnlyHint`
  comes from the same classification (#2374).
- `terrio.xarray.open_rasterio` accepts a `terrio.rio.vrt.WarpedVRT` and returns the warped view
  lazily, as rioxarray does with rasterio's. Windows and dask chunks are warped on demand, and
  nodata, alpha and masks follow the VRT. Before, it failed with `UnsupportedError: format not
  recognized` (#2108).
- `terrio zonal-stats ... out.zarr --weights pop.tif --stats weighted_mean` and
  `terrio::ops::zonal_cube::zonal_cube` with `ZonalOptions::weights` now give the weighted
  statistics of every cell of the cube (each date and band), as a layer output gives them, instead
  of refusing weighted statistics (#2155).
- Zonal statistics take `frac_V`, the share of a zone's valid pixels equal to the value V (their
  covered area with `fractional`), such as `frac_41` for land-cover class 41: exactextract's `frac`
  for that value, in the CLI, Python, the xarray cube, WASM and R (#2153).
- `terrio::ops::raster_clip::vector_bbox_window` returns the pixel window that `gdal raster clip
  --like/--geometry --only-bbox` crops to. When the vector and the raster have different CRSs, it
  transforms the vector's extent bounds into the raster CRS with 21 points per edge, as GDAL does.
  The result is the same window GDAL produces, rather than the smaller one you get by reprojecting
  only the vertices (#2161).
- `terrio.pyogrio.read_dataframe` takes `where=`, an OGR SQL expression, as pyogrio does: only the
  features it matches are read, before `skip_features` and `max_features` apply, and with `bbox` or
  `mask` too. It raised `NotImplementedError` before, so code written for pyogrio with a `where`
  filter had to read the whole layer and filter it afterwards (#2160).
- The xarray zonal cube now takes `weights=`: `da.terrio.zonal_stats(zones, stats=["weighted_mean"],
  weights=w)`, where `w` is a 2-D DataArray on the cube's grid, gives `weighted_mean`,
  `weighted_sum` and `weighted_stddev` for every slice. `ZonalReducer` streams in Python
  (`stream.add(i, values, weights, weight_nodata)`) and JavaScript (`stream.addWeighted(...)`) take
  each window's weights too (#2157).
- Zonal cubes of `terrio.xarray` can be saved and opened again: `encode_geometry()` gives a Dataset
  that `to_zarr`, `to_netcdf` or an Icechunk store takes, and `decode_geometry()` gives the cube
  back, indexed by its geometries. Before, `to_zarr` on the result of `zonal_stats` failed with
  "xarray cannot serialize arbitrary Python objects", because of the Shapely geometries (#2170).
- Zonal statistics have a new statistic, `valid_fraction`: the share of a zone, from 0 to 1, that
  its valid pixels cover. It tells a mean computed over a whole zone from one computed over the few
  pixels that clouds, nodata or the raster's edge left, on every surface: the command line, Python,
  xarray cubes, JavaScript, R and Rust (#2178).
- The zonal cubes of `terrio.xarray` no longer need Shapely: `.terrio.zonal_stats(...,
  geometry_format="wkb")` and `.terrio.decode_geometry("wkb")` give the zones' geometries as WKB
  bytes, and `.terrio.encode_geometry()` stores WKB geometries as well as Shapely ones. Shapely
  geometries stay the default (#2210).
- Converting a GeoParquet file to GeoParquet keeps the type of each attribute column: lists such as
  embeddings, maps, `Float32` and small integers, decimals, dictionaries, and timestamps with their
  unit and time zone. They were written as JSON text, `Float64`, `Int32` or milliseconds without a
  time zone. The conversion is also 1.5 to 6.5 times faster (#2295).
- Converting a GeoParquet file to GeoParquet keeps struct columns whole, such as `names` and `brand`
  in Overture Maps or `assets` in STAC GeoParquet. They were split into one column per member
  (`names.primary`, `names.common`...), so tools made for these files no longer found their columns
  (#2299).
- A `terrio.rio` dataset opened for reading can be pickled, which rasterio's cannot. An object that
  holds open datasets, such as a PyTorch `Dataset`, can then be sent to worker processes started
  with `spawn` or `forkserver` (the default of macOS and Windows, and of Linux from Python 3.14). It
  raised `TypeError: cannot pickle 'terrio.Raster' object` (#2304).
- `terrio.pyogrio.read_dataframe` reads list columns, such as the embeddings of a GeoParquet file,
  as NumPy arrays of their type: 20,000 embeddings of 768 values take 1.8 s and 546 MB instead of
  15.2 s and 1,481 MB. A list with a missing value or a NaN is an array too (it was JSON text or a
  Python list), a list of single-precision reals is a `float32` array (it was `float64`), and a
  range of features (`skip_features`, `max_features`) or a filter gives the type of the layer, no
  longer one guessed from the features read (#2302).
- A `.vpc` is now a point cloud input for `terrio info`, `filter` and `convert`, as PDAL's
  readers.stac reads it: the VPC's tiles are opened only as their points are read, and only those
  whose footprint meets the requested bounds, so a read of a region of a VPC of remote tiles fetches
  only the tiles that overlap it. The tiles must share one CRS (as `vpc build` requires) and one set
  of dimensions. The `VPC` driver joins LAS, LAZ, COPC, EPT, PLY and E57 in the point cloud
  allow-list (#2317).
- List fields are written to GeoParquet as list columns, of the types GDAL writes (`list<int32>`,
  `list<int64>`, `list<double>`, `list<string>`, `list<bool>`), instead of JSON text: the arrays of
  a GeoJSON file, such as embeddings, band lists or tags, are arrays for pyarrow, GeoPandas, DuckDB
  and GDAL without parsing text. `SORT_BY_BBOX=YES` keeps the lists of a GeoParquet file too
  (#2329).
- `SORT_BY_BBOX=YES` keeps the type of each attribute column when a GeoParquet file is converted to
  GeoParquet (`terrio convert in.parquet out.parquet --lco SORT_BY_BBOX=YES`, `terrio.convert`), as
  a conversion without it does. Before, small integers became `Int32`, `Float32` and decimals
  `Float64`, maps and nested lists text, a struct a column per member, and timestamps lost their
  time zone (#2343).
- `terrio concat` and `terrio.concat` keep the type of each attribute column when local GeoParquet
  files with the same columns are joined into one GeoParquet layer: a list such as an embedding
  stays a list, and `Float32`, small integers, decimals, dictionaries, maps, structs and time zones
  stay as they are. Before, a list became JSON text (its NaN values null), `Float32` and decimals
  `Float64`, small integers `Int32`, and timestamps lost their time zone (#2352).
- `write_vector` of a GeoDataFrame, a pyarrow Table or other Arrow data to GeoParquet keeps the type
  of each column: lists such as embeddings, single-precision reals, small integers, categories,
  decimals, structs, times and time zones. Embeddings were written as JSON text, single-precision
  reals as double-precision ones, categories as text, and date-times without their time zone. The
  write is also faster: 12,500 rows with 1,024 values each take 0.4 s instead of 4.3 s, and the file
  52 MB instead of 199 MB. Rust has it as `terrio::arrow::write_geoparquet` (#2358).
- `terrio.concat(..., load=False)` writes the joined file without returning its layers. Files are
  then read and written a part at a time, as `terrio concat` does, not held in memory whole: joining
  eight GeoParquet files of 1,000,000 rows in all, with 64 reals each, takes 3.0 s instead of 8.4 s
  and 0.6 GB of memory instead of 4.7 GB (#2363).
- Python can index point cloud tiles in a virtual point cloud: `terrio.build_vpc(inputs, dst)`
  writes a `.vpc` of LAS, LAZ, COPC and EPT tiles or folders of them, as `terrio vpc build` does,
  and returns the number of tiles. `terrio.open_points`, `read_points` and `convert_points` are now
  documented and tested to read a `.vpc` as one point cloud, opening only the tiles that meet the
  bounds asked for. `build_vpc` and `terrio vpc build` now link a local `ept://` dataset relative to
  the `.vpc`, as other local tiles are: a relative one could be read only from the directory the VPC
  was built in (#2365).
- Python now exports `crs_info`, `crs_equals`, `crs_to_proj4`, `crs_to_proj4_gdal`,
  `crs_to_projjson`, and `crs_to_wkt1_strict` at the top level of `terrio`, matching the top-level
  CRS helpers already exported in JavaScript (`describeCrs`, `crsEquals`, `crsToProj4`,
  `crsToProj4Gdal`, `crsToProjjson`, and `crsToWkt1Strict`) (#2376).
- Zarr: positions after the name of an array fix its first dimensions other than x and y, as GDAL
  names a slice: `ZARR:"store":/temperature_2m:3990:4` is one band, and
  `ZARR:"store":/temperature_2m:3990` keeps the other dimensions as bands. An array of more than
  65,536 bands, such as an archive of forecasts by run and lead time, can now be opened, in every
  binding (#2384).
- `terrio-js/zarr` gives the dimensions of an array and the values of their coordinates:
  `dimensions` has the name and size of each, and `coordinates("time")` reads the dates of the
  bands, as numbers, with their attributes (`units`, `calendar`) (#2390).
- `terrio-js/zarr` reads the overviews of a Zarr array: `overviews` has the size of each level of
  its `multiscales` layout, and `read({ overview: 2 })` reads one, as in `terrio-js/cog` (#2391).
- An Icechunk repository opens in a web page by its link, in `openUrl` and in `openZarr` of
  `terrio-js/zarr`: `openZarr("https://…/dem.icechunk", { array: "dem" })` reads its arrays by
  window as those of a Zarr store, at the last commit of `main` (#2392).
- `translate` accepts south-up, mirrored and rotated rasters, which it refused with "only north-up
  rasters are supported", and places the output as `gdal_translate` does. VRTs with such a
  geotransform, which could not be opened at all, can now be read, translated and warped (#2410).
- terrio-crs now carries the EPSG dataset v13.108 (PROJ 9.9.1's database, 2026-11-30) instead of
  v13.102: 1,478 more EPSG CRSs, 1,420 of them the new US State Plane Coordinate System of 2022
  (such as NATRF2022e2020 / California, EPSG:21971), with the transformations PROJ 9.9.1 uses.
  `SpatialRef::to_proj4_gdal` (Python `terrio.rio.CRS.to_proj4()`) writes the right signs in
  `+towgs84` for 601 CRSs whose only transformation is registered from WGS 84, 598 of them ESRI
  codes such as ESRI:102043: it reproduced a PROJ bug fixed in 9.9.1 (OSGeo/PROJ#4914) that left all
  seven parameters uninverted (#2264).

### Fixes

- A GeoTIFF or COG written over an existing file replaces it cleanly, as GDAL does, from every
  writer: the old file's `.msk`, `.ovr`, `.msk.ovr` and `.aux.xml` are removed. They stayed beside
  the new file, so its reads could give the old mask, overviews, nodata or statistics (#2100, #2107,
  #2109, #2135, #2148, #2171, #2179).
- A write over an existing GeoTIFF or COG that fails, with the disk full for example, leaves the old
  file instead of an empty one (#2149, #2158).
- Temporary files of remote copies, downloads, archive members, point cloud writers, the
  OpenStreetMap reader, SOZip writes and vector conversions go in the directory `TERRIO_TMPDIR`
  (else `CPL_TMPDIR`) names. They filled the system's, which is memory on some servers (#2129,
  #2137, #2141).
- Every operation on a raster's own grid keeps a raster without georeferencing as it is, on every
  surface. They wrote a fallback grid (origin `(0, rows)`, pixel size 1) as if it were real.
  `fill-nodata`, `interpolate-na` and other commands that read a GeoTIFF whole also keep the
  dataset's metadata items (#2229).
- Writing vectors in an unnamed custom WKT 2 CRS no longer labels them with an unrelated EPSG code
  taken from one of the CRS's parameters (#2225).
- Between two compound CRSs, the horizontal datum shift uses the point's height instead of 0, as
  PROJ 9.9.1 does. The results were about 4 to 5 cm off at 3,000 m (#2277).
- Operations under `terrio.thread_limit(n)` no longer spread over the whole thread pool when they
  write streamed GeoParquet, read OpenStreetMap files, compute zonal statistics or warp with `sum`
  (#2204).
- The optional GDAL backend reports a fatal read error met while reading vector features, instead of
  returning part of the layer (#2344).
- Reading GCPs or RPCs of a remote TIFF, and warping a remote GeoTIFF or COG to disk, use range
  requests instead of downloading the file. A raster whose geotransform is a unit-pixel north-up
  grid is no longer taken for one without georeferencing (#2309).
- A COG without a mask written under a memory limit by a pool of 1 to 4 threads is written again.
  0.15.0 refused it (#2087).
- Two reads of an Icechunk repository no longer wait for another thread's manifest fetch for ever or
  for too long (#2167).
- `terrio warp` and `terrio mosaic` keep the scale and offset of each band. The output lost them, so
  packed data such as MODIS reflectance no longer said what its numbers mean. `terrio mosaic -b`
  also selects the bands when the mosaic is reprojected (#2400).
- Mosaics of subdatasets of HDF4, netCDF, HDF5, Zarr and GeoPackage files, such as
  `NETCDF:"a.nc":v`, open from any folder, and writing one as a VRT can no longer destroy its own
  input. terrio took the whole name for a path, instead of the file inside it (#2418, #2420).
- `Raster.to_bytes(driver="COG")` of a lazy GeoTIFF that has overviews copies them, as
  `Raster.write` does, instead of computing them anew (#2163).
- COGs written by Python's `Raster.write` and `to_bytes`, the pipeline and JavaScript's `toBytes`
  compute their overviews in the source's blocks, as `terrio convert` and GDAL do. The pixels change
  only for sources such as Float64 with infinities (#2208).
- `terrio.convert` keeps the source's dataset mask in a GeoTIFF or COG with `srcwin` or `overview`,
  and refuses a format that cannot hold it (PNG, Zarr, AAIGrid) instead of dropping it without a
  word, as the command line does (#2154, #2159).
- A read of an Icechunk array whose virtual chunk lies in a file its server refuses (HTTP 403) fails
  with that status, instead of saying the file is missing (#2139).
- Writing over a hard link of the source is refused by `mosaic` (VRT output), `enhance`, `pixel-info
  -o` and `export-schema -o`, as the same path or a symbolic link already was. They replaced the
  source (#2196).
- `terrio mosaic` refuses a virtual mosaic written over one of its own sources, and `terrio.mosaic`
  picks a virtual mosaic as `terrio mosaic -f` does: `format` first, then the `.vrt` extension
  (#2136, #2143).
- `dnf install terrio` from Fedora COPR gives the current release again: the package now installs
  the static binary of the GitHub release, as `terrio-bin` on the AUR does. The last version COPR
  built was 0.5.0 (#2086).
- `terrio.list_layers` of a remote FlatGeobuf now reads only its header, in one request for its
  first bytes. Before, it downloaded the whole file to a temporary copy just to name its one layer
  (#2090).
- `to_raster(region=...)` of a dask array that fails no longer lets blocks still being computed in
  dask's other threads land after the error: once the error is raised, the writer waits for the
  blocks being written and refuses later ones, so a retry made right after the failure is not
  overwritten (#2092).
- Writing a raster to a Zarr store named like one of its own coordinate arrays is now refused with a
  clear error. Before, the coordinate array silently overwrote the raster: `X.zarr` and `Y.zarr`
  with GDAL's default names, and `x.zarr` and `y.zarr` with `GEOREFERENCING_CONVENTION=CF`. The
  write reported success and the raster was lost (#2106).
- With the `gdal` feature, `open_vector` with a bbox on a remote GeoPackage that changes on its
  server during the read now fails with "the remote database changed while it was being read"
  instead of silently returning rows from the file's new version through GDAL (#2127).
- Uploads now wait for a server's `Retry-After` before a retry, as reads already do. An upload to a
  store that throttles with `503` and `Retry-After: 5` used its retries in about 3.5 s (0.5 s
  backoff, doubled) and failed; a read of the same store waits as asked and succeeds (#2132).
- A write to an S3-compatible endpoint (`AWS_S3_ENDPOINT`) now follows the region its server names
  in `x-amz-bucket-region`, as a read already does. Before, a write accepted only lowercase names of
  letters, digits and `-` (`s3::valid_region`), so a server naming its region `RegionOne` or
  `my_region` made the write fail with the server's 400, while a read of the same bucket worked
  (#2134).
- A Zarr write with large chunks no longer gets killed in a small container. Chunks written in
  parallel were bounded by a fixed 1 GiB (`CHUNK_BATCH_BYTES`), whatever memory the process could
  use. They are now bounded by the smaller of that and half of the usable memory left beyond the
  block of samples being written, and at least one chunk. Reads already apply the same
  half-of-usable-memory rule (#2175).
- In the browser build (WASI, terrio.dev/web), a command whose output already existed failed for
  most formats: `terrio: cannot replace 'o.tif': Function not implemented (os error 52)`. It now
  replaces the file, as the native build does (#2183).
- `terrio vector-clip` of a local FlatGeobuf, GeoPackage or GeoParquet file reads only the features
  near a `--bbox` or WKT `--geometry` given in the input's CRS. An invalid geometry far from the
  region no longer stops the command, and the whole file is no longer held in memory (#2186).
- In the browser build (WASI, terrio.dev/web), `overviews`, `edit-raster` and `update-raster` now
  change a GeoTIFF; they refused every file with `'/in.tif' is read-only` (#2188).
- `terrio nearblack --update` (and `clean-collar --update`) no longer leaves a hidden
  `.tmpXXXXXX.aux.xml` file beside a GeoTIFF whose bands have different nodata values (#2191).
- On Linux and macOS, replacing a private file (mode 0600, for example) no longer leaves its new
  content readable by other users while it is written (#2190).
- `terrio set-geom-type --layer-only --geometry-type TYPE`, and `--geometry-type GEOMETRY`, write
  the requested geometry type in a GeoPackage's layer declaration. Before, the declaration was
  inferred from the features, so the requested type was lost. A `--layer-only` type that the
  features do not fit is now an error (#2187).
- Updating a PMTiles or MBTiles archive (`convert --append`, `update`), appending a subdataset to a
  netCDF file (`APPEND_SUBDATASET=YES`) and `terrio preview --overwrite` now replace the output
  through the shared atomic write: an output that is a symlink stays a link and its target is
  updated, the file keeps its permissions (a 0600 file no longer becomes 0644), and a file or link
  that already sits at the temporary name is left alone (#2189).
- Updating a vector dataset in place (`terrio update`, Python `update_vector` with a path) now keeps
  its files' permissions (a 0600 file no longer becomes 0644), and an output that is a symlink to a
  dataset of one file (GeoJSON, FlatGeobuf, CSV...) stays a link whose target is updated (#2193).
- A PMTiles archive whose header claims a part larger than the memory the process can use now gives
  an error; it aborted the process (in Python, the interpreter): `memory allocation of 4398046511104
  bytes failed` (#2198).
- Choosing a layer by the file's name (`--layer points` for `points.gpkg` whose only table is `pts`)
  now works for a remote file whose URL has a query or a fragment, such as a signed or versioned URL
  (`?sig=a/y`, `?v=1.2`). The name was taken from the whole URL, so `?v=1.2` gave the name
  `points.gpkg?v=1` and a `/` in the query gave the query's last segment, and the read failed with
  "no layer named points". It affected the streamed `terrio convert` of a remote GeoPackage,
  `open_layers`, and the bbox read of a remote FlatGeobuf (`open_vector` with a bounding box)
  (#2197).
- A STAC search or a page of an OGC API answered 429 or 503 with `Retry-After: 0` is now asked again
  after the retry delay; all its retries were sent at once, within a few milliseconds, and the read
  failed (#2200).
- Converting a remote GeoPackage that is replaced on its server during the read now fails with `the
  remote database changed while it was being read`, instead of writing rows that may come from two
  versions of the file (#2201).
- A vector layer read from a file in a compound CRS keeps it when it is written: before, `EPSG:7415`
  (RD New + NAP height) was written as `EPSG:28992`, without its height part, and GML refused the
  layer. `raster::CrsInfo::from_epsg` holds the WKT GDAL writes for the code, where some generated
  WKTs described another CRS (#2213).
- Rasters opened whole keep the mask of the file, as rasters opened lazily do: in Python
  (`terrio.open`, `open_raster`, `open_bytes`), in R (`tr_raster(lazy = FALSE)`, `tr_open_bytes()`,
  and the windows and crops read from any raster), and in JavaScript for a GeoTIFF in a zip archive.
  Masked pixels no longer pass for valid ones in `warp`, `clip_raster`, `fill_nodata`,
  `interpolate_na` or a written GeoTIFF or COG, and read as `NA` in R. In Python, `clip_raster` of a
  masked source also returns a `Raster` with its mask, instead of requiring `dst`. On every surface,
  `fill_nodata` and `interpolate_na` with `nearest` keep the band's color table, categories and
  metadata items, and `fill_nodata` its description, unit, scale and offset too (#2218).
- A shapefile written from a layer in a WKT 2 CRS without an EPSG code gets a `.prj` that GDAL
  reads: WKT 1, with the CRS's name, as terrio already writes for rasters. Surfer, PCRaster, GRASS
  ASCII and Arc/Info grids with such a CRS in their `.prj` no longer take the EPSG code of one of
  its parameters: a custom transverse Mercator was read as EPSG:8807, "False northing", which is
  also NAD83 / Alaska zone 5 + NAVD88 height. A compound CRS without a code in such a `.prj` gets
  the code of the registered compound CRS of its two parts: British National Grid + ODN height is
  EPSG:7405, not EPSG:27700. One that is not registered gets no code and keeps its height (#2233).
- `terrio.xarray`'s `.terrio.clip()` now fills masked pixels of integer `DataArray`s that have no
  nodata value using the data type's default nodata (`NODATA_DTYPE_MAP`, such as 65535 for `uint16`
  and -32768 for `int16`) and writes `_FillValue` on the result, instead of casting `NaN` to the
  integer type with a NumPy `RuntimeWarning` and leaving `nodata` unset (#2243).
- `warp` with both `crop_to_cutline` and `cutline_all_touched` (`--crop-to-cutline --wo
  CUTLINE_ALL_TOUCHED=YES`, and R's `tr_clip(mask = TRUE, all_touched = TRUE)`) now grows its output
  outwards to the source's pixel edges. The output was cropped inwards, or started from the
  cutline's own extent at a set resolution, which dropped pixels the cutline touches along its edges
  (#2248).
- `centroid`, `buffer`, `simplify` and the other geometry commands that work feature by feature
  write their result to `/dev/stdout`. They discarded it and reported success (#2284).
- `translate`, `warp`, `mosaic`, `dem`, `neighbors`, `enhance`, `clean-collar`, `catalog`,
  `create-raster` and `edit` write their result to `/dev/stdout`: they discarded it and reported
  success. Every command now refuses `/dev/stdout` appended to a file that has content (`>> file`),
  instead of replacing that content (#2287).
- Writing a raster as netCDF-4 (`FORMAT=NC4` or `NC4C`) with a global attribute too large for the
  format's object header (64 KiB) is now an error that names the attribute. Before, terrio reported
  success and wrote a file that could not be read back. `FORMAT=NC`, the default, has no such limit
  and still writes it (#2307).
- Writing GRIB2 with fewer `PDS_TEMPLATE_NUMBERS` than the product definition template needs is now
  an error, as in GDAL. Before, terrio reported success and wrote a file that GDAL may not be able
  to open (#2306).
- `terrio warp` in the CLI and every binding, and `terrio raster-clip`, Python's `clip_raster` and
  R's `tr_clip()`, keep the source's dataset and band metadata items, as `gdalwarp` and `gdal raster
  clip` do. With several sources, an item that a later source holds with another value, or that only
  a later source has, becomes `*`. `terrio warp --nomd` (`copy_metadata=False` in Python,
  `copyMetadata: false` in JavaScript, `copy_metadata = FALSE` in R) leaves out the items, band
  descriptions and units (#2300).
- A band selected from a netCDF or GRIB file keeps its own metadata items, such as its time, in
  `terrio translate -b`, `terrio pipeline ... select`, `fill-nodata --band` and `interpolate-na
  --band`, and in the functions behind them. Before, the output kept the numbered items of every
  source band, so the third time step, extracted with `-b 3`, was labelled with the first one's
  time. netCDF bands also have their items as band metadata, as GDAL gives them (#2308).
- A GeoParquet file written by terrio keeps its geometry column when pyarrow reads it and writes it
  again. pyarrow gave its table no `geo` metadata, so a file written from that table
  (`pq.read_table`, `pq.write_table`), or through `pyarrow.dataset`, was no longer GeoParquet: its
  geometry was a column of bytes without a CRS. Files written by GDAL and GeoPandas did not have
  this problem (#2318).
- PCRaster maps are written with the raster's own CRS, data type and value scale, from every
  interface (Rust, CLI and MCP, Python, JavaScript, R). Before, `terrio translate --a-srs` kept the
  old CRS in the `.prj` file, `--ot Float32` of an integer map wrote integers or failed, and GDAL's
  ordinal maps were read as drain directions (`ldd`) and could not be copied (#2305).
- `terrio convert --overwrite` (and `terrio.convert(..., overwrite=True)`, and the commands that
  change geometries one by one, such as `simplify`) over a GeoParquet, FlatGeobuf, GeoJSON
  (`.geojson`), GeoJSON text sequence or CSV file now writes what it writes to a new file, a chunk
  of features at a time. It read the input and the existing file whole, turned the list columns of
  GeoParquet into text, and failed when the existing file was damaged, such as one left by a run
  that was killed (#2312).
- `terrio.pyogrio` gives a field that a GeoPackage, FlatGeobuf or GeoParquet file declares as 64-bit
  the type `int64`, as pyogrio does, whatever its values. It was `int32` when all the values read
  fit in 32 bits, so the type of an identifier changed with the rows read, and arithmetic on it
  could overflow without an error (#2322).
- `terrio pipeline` keeps the dataset's metadata items, such as `SENSOR=ETM`, after `resize`,
  `reproject`, `set-type` and `materialize`, as `gdal raster pipeline` does; before, the output had
  none of them. `fill-nodata`, `interpolate-na` and the palette conversions keep them for formats
  that terrio reads whole, such as PCRaster, as they already did for GeoTIFF. The Rust, Python and
  JavaScript functions for these do the same (#2331).
- `terrio convert` and Python's `terrio.convert` write the list fields of a source to GeoParquet as
  list columns also when they read the source whole: with `--append`, and from TopoJSON, a `.json`
  name, OGC API Features and most files at a URL. These wrote JSON text (#2332).
- `terrio vector-clip` from a GeoParquet file to a GeoParquet file keeps the type of each attribute
  column: a list such as an embedding stays a list, and `Float32`, small integers, decimals,
  dictionaries, structs and timestamps stay as they are. Before, a list became JSON text, `Float32`
  became `Float64` and `Int8` became `Int32` (#2339).
- `terrio sort` from a GeoParquet file to a GeoParquet file keeps the type of each attribute column:
  a list such as an embedding stays a list, and `Float32`, small integers, decimals, dictionaries,
  structs and timestamps stay as they are. Before, a list became JSON text, `Float32` became
  `Float64` and `Int8` became `Int32`. The order of the features is the same as before (#2341).
- `terrio concat` into a file that another append or overwrite is updating now stops with "is being
  updated by another append or overwrite", as `terrio convert --overwrite` does. Before, it wrote
  the file anyway, and one of the two results was lost (#2353).
- `write_vector`, `Layer.from_geojson` and the other Python functions that take vector data now
  accept a GeoDataFrame with date, date-time, array, bytes or decimal columns, which raised
  `TypeError: Object of type Timestamp is not JSON serializable`. A column of the frame named `id`
  keeps its values: the index replaced them. The index is no longer written as a text field `id`:
  the default one is left out, and one that has a name or does not hold integers becomes a column of
  that name (`index` without one), as GeoPandas' `to_file` writes it (#2357).
- `edit`, `rename-layer`, `create` and `pipeline` refuse to write over an existing Shapefile without
  `--overwrite` also when it is named without its extension (`roads --format Shapefile`), or when
  only some of its files are there (`roads.dbf` without `roads.shp`). They replaced those files
  without a word (#2370).
- Times of day and durations in a GeoParquet file are read as text (`10:20:30.500`, `PT90S`). They
  came out empty, without a warning (#2375).
- The notebooks of the browser playground (terrio.dev/lite) say which download failed, and why, when
  a sample file cannot be fetched. They saved the server's error page as the file, and the next cell
  failed with "TIFF signature not found" (#2380).
- Zarr: the projected grids of a Sentinel-2 product of the EOPF (Earth Observation Processing
  Framework, ESA's new format) have their CRS, in every binding: it was "unknown", as the product
  names it on its root group only (#2383).
- terrio-js: a FlatGeobuf or GeoParquet file opened with `openUrl` gives its CRS in `crs`, as a
  raster or a point cloud does. It was `undefined` until the file was read (#2387).
- terrio-js: a file opened by URL has its right size when the server compresses it and does not
  expose `Content-Range` to other origins, as GitHub Pages does. `openUrl` took the length of the
  compressed file, and a read then failed with "FlatGeobuf: truncated file" (#2386).
- `max_points` with a box counts the points of a COPC or EPT dataset that are in the box. It counted
  those of the whole octree nodes that reach it, so a small box came back with a few points, far
  from the limit: 64 points of the 10,284 in the box with a limit of 150,000. All of them are read
  now (#2389).
- `terrio-js/zarr` is a small module again: 0.83 MB in place of 5.8 MB (0.35 MB gzipped in place of
  2.5 MB). Since 0.15.0 it held the CRS engine and its EPSG database, which it is made to leave out
  (#2393).
- `terrio warp -r sum` no longer writes a 0 (or a 1, for Byte with nodata 0) where the output should
  be nodata, when an output pixel's edge passes the edge of a valid source pixel by rounding error
  only, on a grid not rotated against the source (#2397).
- `terrio warp --grid-invariant false` now gives the same values as GDAL 3.13.4 when a raster is
  reduced more than twofold and processed in several chunks. Before, every chunk after the first
  could differ. The default sampling is unchanged (#2401).
- Opening a Zarr array with a malformed, excess, or out-of-range `:index` selector (such as
  `ZARR:"store.zarr":/a:`, `/a::1:2`, `/a:+1:2`, or `/a: 1:2`) now returns the same native refusal
  from `open_raster` and `open_raster_lazy` when the optional `gdal` feature is enabled, instead of
  falling back to GDAL and silently opening the unsliced array or a different slice (#2403).
- `warp` with an area resampler (`sum`, `average`, `rms`, `mode`, `min`, `max`, `med`, `q1`, `q3`)
  no longer fills output pixels beside valid data that only floating-point rounding puts over it, as
  happened with fine pixels at large coordinates (0.1 m pixels in UTM) and on rotated grids (#2406).
- `terrio` now reads JPEG 2000 files whose tiles have more tile-parts than their headers declare.
  Before, the extra parts were dropped, so a read could fail or return wrong pixels without an error
  (#2407).
- terrio now asks for `zrip` 0.8.30 or newer. It asked for 0.8.25, but uses a function 0.8.30 added,
  so a project whose lock file held an older `zrip` failed to compile with "no method named
  `decompress_to_slice`" (#2430).
- Writers of `.vrt` files (`mosaic`, `warp`, `pansharpen`, `dem` and Python's
  `terrio.rio.shutil.copy`) refuse a destination that is not local, such as `s3://bucket/out.vrt`,
  before they write or request anything, as `translate` and `convert` do. They wrote it under the
  working directory when a directory of that name existed there. `rpftoc-create` refuses such an
  input or output too (#2440).
- Writers of netCDF, XYZ, raster index and vector index files that cannot stage their output in a
  directory written as a location, such as `ftp://user:password@example.com/dir`, name it without
  its userinfo in the error (#2441).
- Errors that quote a service's reply also leave out the request's query when the reply writes it
  with XML character references, such as `&#34;` for a quote. Before, a quoted value, a signature
  among them, could be shown (#2442).
- A `user:password@` before the bucket or container of a `/vsis3/`, `/vsigs/` or `/vsiaz/` name is
  left out of errors, as it is for the `s3://` form. A `gs://`, `az://`, `/vsigs/` or `/vsiaz/` name
  that holds one is refused without a request; it was sent to the store in the request's path
  (#2445).

### Performance

- `terrio.clip_vector` of a local FlatGeobuf, GeoPackage or GeoParquet file holds only the features
  near the region when it is given in the input's CRS: about half the peak memory and a third to
  half less time on layers of 400,000 features (#2121).
- `sieve` labels areas over runs of equal pixels, in strips labelled in parallel: 3 to 48 times
  faster in memory and 1.1 to 5 times end to end with the CLI, with the same output (#2118).
- `polygonize` labels regions the same way: 3.8 to 6.8 times faster in memory and 1.2 to 5.4 times
  end to end with the CLI, with the same features (#2124).
- `neighbors` medians over odd square kernels of equal weights no longer sort every window: 1.1 to
  24 times faster end to end with the CLI, with the same values (#2173).
- `centroid`, `make-valid`, `buffer`, `is-valid`, `singlepart` and `vertices` (CLI and MCP) stream
  their input chunk by chunk in parallel instead of holding every layer in memory. On a GeoPackage
  of 4 million vertices the peak drops from 414 to 85 MiB for `centroid` and from 520 to 132 MiB for
  `buffer`, with the same output (#2252, #2254, #2259).
- `terrio fill-nodata` reads only the selected band and fills it in place, without a second copy of
  the raster (#2253).
- `terrio rasterize` burns features as they are read instead of holding the layer, reads only the
  header of a `--like` raster, and takes 4 to 14% less time on polygons (#2269, #2415).
- Fractional zonal statistics compute each zone's pixel coverage from the polygon edges that cross
  each row, and other zones build their spans from the rasterizer's scanlines, without a window of
  the zone's bounding box in memory (#2297).
- The Deflate compressor of GeoTIFF and COG has no `unsafe` code left and is about 5% faster, with
  the same bytes (#2144).
- Programs that use more than 1 MiB of distinct CRS definitions no longer lose the whole definition
  cache when it is full, and a `Transformer` shares definitions instead of copying them (#2311).
- Lossy WebP images decode at libwebp's speed on x86-64, more than twice as fast as before, in COGs,
  GeoPackage, MBTiles and PMTiles tiles, and `.webp` files. AVX2 is used on processors that have it
  (#2263, #2274).
- `warp` with nearest resampling, in the per-pixel path (`kernel_version="3.13"` with
  `grid_invariant=False`), takes 18 to 29% less time on one thread. The output is byte-identical
  (#2110).
- A whole read of an uncompressed GeoTIFF or COG (one band, or bands stored as planes) of 4 Mi
  samples or more copies its chunks into the output on several threads, instead of on the calling
  thread alone: a 4096² Float32 COG reads in 23 ms instead of 32 ms with 4 threads (GDAL: 20 ms)
  (#2115).
- `terrio.open_vector(url, bbox=...)` of a GeoPackage at a URL reads the R-tree's nodes and the
  pages of the rows it finds by range requests, as `terrio.open_stream` does, instead of downloading
  the whole file: a 294 MB table read with a box of two rows fetches 0.1 MiB in 16 requests, where
  it fetched 294 MiB. A file where a download is the better read (a layer without an R-tree or a
  feature count, a box that holds a layer's extent or finds rows on more than half of the pages) is
  downloaded as before (#2117).
- A remote netCDF-4 or HDF5 file (`https://`, `s3://`, a `NETCDF:`/`HDF5:` subdataset name or a bare
  `.nc`/`.h5` URL) is read in place by range requests instead of being downloaded whole at each
  open: opening a 67 MB file fetches 1–2 MB instead of 54–67 MB, a second open fetches nothing more,
  and a 256² window 3.5–10 MB (#2133).
- `open_stac` cubes of remote files are computed faster: when dask computes chunks of one time step
  each in a regular order, terrio fetches the bytes of the next ones in the background, so a worker
  no longer waits for the server at each chunk (#2228).
- `zonal_stats` of an `open_stac` cube of remote TIFF files is about twice as fast from a distant
  cloud store: it knows which chunks it will read, and has them fetched ahead in the order dask
  computes them (#2239).
- Computing an `open_stac` cube of remote TIFF files is 1.8 to 2.4 times as fast from a distant
  cloud store, whatever is computed: a mean, a composite, a copy to Zarr. The chunks are fetched
  ahead in the order dask will read them (#2240).
- Computing an `open_stac` cube is 2 to 3 times as fast from a distant cloud store for images in
  another CRS or at another resolution than the cube's, as on both sides of a UTM zone boundary:
  their windows are fetched ahead, like those of the other images (#2242).
- Computing an `open_stac` cube with `merge_days=True` is 1.9 to 3.6 times as fast from a distant
  cloud store: the images of a merged day are fetched ahead too, wherever no earlier image of the
  day overlaps them (#2246).
- `terrio calc` reads GeoTIFF inputs and writes GeoTIFF and COG outputs a strip of rows at a time,
  so its memory no longer grows with the raster: on a 16384 x 16384 Float32 raster, `calc "A*2"`
  peaks at about 380 MiB instead of 3.1 GiB, in the same time. Rust callers get the same through the
  new `ops::calc::calc_to_path` (#2258).
- `terrio.xarray.open_stac` keeps the default size of the HTTP cache (64 MiB) instead of lowering it
  to 16 MiB, so chunks that share source tiles download them once. On Sentinel-2 images in S3, a
  cube with `merge_days=True` downloads 30% less, and one on the grid of the next UTM zone 22% less
  (#2260).
- Contiguous datasets of local HDF5 and netCDF-4 files are read straight into the pixels, by several
  threads: with 4 threads, a 48 MB Float32 dataset takes 8 ms instead of 31 ms read whole (GDAL 18
  ms), and one of its bands 4 ms instead of 33 ms (GDAL 7 ms) (#2262).
- Reading a whole FlatGeobuf file as Arrow record batches or a data frame is 4 to 5 times faster,
  with every column or a selection of them: a 129 MB file of polygons takes 159 ms instead of 700 ms
  with 4 threads (GDAL 208 ms). Reads with a bounding box take as long as before (#2261).
- `terrio contour` writes lines as they are finished instead of building the whole layer first, so
  its peak memory no longer grows with the number of lines. Rust callers get the same through the
  new `ops::contour::contour_to_path` (#2270).
- `terrio.rio.open` takes about half the time for a GeoTIFF whose CRS is not asked for: 0.20 ms
  instead of 0.38 ms for a WebP COG, 0.25 ms instead of 0.51 ms for a Float32 Zstandard one. Opening
  a file and reading its `crs` takes the time it took (#2275).
- `pansharpen` is about 9 times faster: an 8,000 × 8,000 panchromatic image with three Byte bands
  takes 2.3 s instead of 20.5 s on 4 cores, with the same pixels. This covers the command,
  `terrio.ops`, the JavaScript operation and the reads of a pansharpened VRT (#2278).
- Several threads reading one GeoTIFF or COG share the processors better. With two reading threads,
  16 windows take about a quarter less time (median over 16 compressions and layouts), and a WebP
  COG takes 84 ms instead of 141 ms. A single small window is also a little faster, median 5%. This
  applies to Rust and Python on targets with threads (#2276).
- `tile` renders the tiles of the maximum zoom in parallel: 246 PNG tiles (zooms 8 to 13) of an RGB
  image take 7.7 s instead of 13.3 s on 4 cores, with the same bytes in every tile. This covers the
  command, Python and Rust; WebAssembly still renders them in turn (#2281).
- `concat` merges files a chunk of features at a time when the output is one layer: two FlatGeobuf
  files of 64 MB take 108 MB of memory instead of 1,353 MB and half the time, with the same output.
  Warnings raised while a vector conversion reads ahead now reach the caller (#2283).
- `set-field-type` changes a layer a chunk of features at a time when it writes a new dataset: a
  FlatGeobuf file of 64 MB takes 89 MB of memory instead of 636 MB and half the time, with the same
  output (#2289).
- `partition` no longer holds its whole input in memory: splitting a FlatGeobuf file of 64 MB takes
  76 to 129 MB of memory instead of 361 to 381 MB, and less time, with the same files (#2290).
- Two threads that read windows of the same or different compressed, tiled GeoTIFFs at once now
  share the decode threads, and take about 0.8 times as long on 4 cores (Rust, CLI, Python): 0.80x
  for WebP, 0.85x for Zstandard with a predictor and 0.79x for LERC. Reads by one thread, or by as
  many threads as there are cores, take as long as before, as do strips and uncompressed tiles
  (#2293).
- `terrio clean` (CLI and MCP) now reads, cleans and writes a chunk of features at a time, in
  parallel, instead of holding every layer in memory twice: on 47,000 contour lines (a 201 MiB
  GeoPackage), peak memory drops from 951 to 95 MiB and the time from 0.9 to 0.4 s, with the same
  output. Rust gains `GeometryOp::Clean { snap_grid }` for `vector_geom::apply`,
  `VectorTranslateOptions::geometry_op` and `stream::convert` (#2296).
- Two threads that read windows of the same GeoTIFF at once no longer keep opening decoders for it,
  and opening a GeoTIFF reads its header once instead of twice (#2310).
- Reading a window of a tiled GeoTIFF that covers one tile for each core keeps every core busy:
  repeated windows are read in up to 20% less time (#2325).
- Window reads of a tiled GeoTIFF that follow a wider read, such as a whole file, are no longer
  slowed by the decode thread that the wider read left: 16 WebP windows are read in 11% less time
  (#2328).
- `terrio.pyogrio.read_dataframe(columns=...)` reads only the columns it needs from a GeoParquet
  file: one column and the geometry of 485,000 Overture places take 1.5 s and 322 MB instead of 6.8
  s and 1,292 MB, and 11 MB instead of 61 MB are fetched when the file is at a URL. Every column was
  read and decoded before, then dropped (#2321).
- `terrio.pyogrio.read_dataframe(bbox=...)` and `mask=` read only the features near the area from a
  GeoParquet, GeoPackage, FlatGeobuf or Shapefile file, through its index or bounding boxes: 2,283
  of 485,000 Overture places take 0.7 s and 202 MB from GeoParquet instead of 12.7 s and 2,900 MB,
  and 4 MB are fetched instead of 61 MB when the file is at a URL (3 MB instead of 627 MB for a
  GeoPackage). The whole file was read before, then filtered (#2324).
- Reading a whole GeoPackage layer into memory is up to 8 times faster on a machine with many cores:
  1 million points open in 1.4 s instead of 11.6 s with 16 threads, and in 1.1 s instead of 1.9 s
  with 4. This concerns `open_vector` in Rust and Python, and what is built on it, such as
  `terrio.pyogrio.read_dataframe` (#2335).
- `terrio.pyogrio.read_dataframe(..., read_geometry=False)` no longer reads the geometries of a
  GeoParquet file. The attributes of 1 million polygons take 1.3 s and 373 MB instead of 2.0 s and
  714 MB, and from a URL 4.8 MB are fetched instead of 68.5 MB. `FeatureReader::skip_geometry` is
  now public in Rust (#2336).
- A GeoTIFF larger than `TERRIO_RIO_IN_MEMORY_LIMIT` (512 MB) written window by window through
  `terrio.rio` in mode `w` is compressed and written while its windows come, instead of being kept
  in a temporary file and compressed when the dataset is closed. Writing the predictions of a model
  over a large raster, one block after the other, takes 9 s instead of 27 s for four Float32 bands
  of 16,384 x 16,384 pixels with ZSTD (rasterio: 8 s) (#2338).
- GeoTIFF reads in Rust, the CLI/MCP and Python are faster and take less memory. A whole 4096 x 4096
  image read in a fresh Python process takes 13% less time with JPEG tiles, 6% less with LERC, and
  28% (Float32) to 38% (UInt16) less with Zstandard, and peaks 3 to 7 MB lower. Reads of one window
  and of an overview are 12 to 29% faster for those formats, and Deflate gains up to 9%. In Python,
  `terrio.rio` fills in a dataset's tags, scales and other metadata at their first use instead of at
  opening (#2348).
- Reading a dictionary column of a GeoParquet file (a pandas `category`) into features no longer
  takes a time that grows with the square of the number of rows in a batch: it is now as fast as the
  same column stored as plain text. Every read of such a file through features is concerned:
  `terrio.open_vector`, and conversions to GeoPackage, FlatGeobuf and the other formats (#2350).
- JPEG-compressed GeoTIFFs are read faster in Rust, the CLI/MCP and Python on x86-64. A whole 4096 x
  4096 RGB image read in a fresh Python process takes 17% less time on one thread and 8% less on
  four. Read again and again in one process, whole images take 5 to 14% less time, and 1024 x 1024
  windows now come within 5% of GDAL 3.13.3's time instead of 13%. Large tiles also take less
  memory: up to 7 MB less at peak with tiles of 1024 x 1024 (#2351).
- Deflate is decompressed faster in GeoTIFF files (tiles and strips) and in the zlib, gzip and Blosc
  zlib chunks of Zarr arrays, on every surface (Rust, CLI and MCP, Python, JavaScript/WASM). Whole
  reads of 4096 x 4096 GeoTIFFs in a new process take 7 to 28% less time on 4 threads, most for
  16-bit rasters, and windows of 1024 x 1024 pixels 9 to 22% less; the Zarr arrays measured are read
  whole in 8 to 15% less time. Pixels and memory are unchanged (#2354).
- Float32 GeoTIFFs written with the floating-point predictor (`PREDICTOR=3`) are read faster on
  x86-64: a 4096 x 4096 raster compressed with Deflate is read in 4 to 8% less time, and a window of
  1024 x 1024 pixels in about 10% less. Pixels and memory are unchanged (#2355).
- Reading GeoParquet files with long list columns, such as embeddings of 1,024 values, no longer
  slows down with the square of the batch size: `terrio.read_arrow` of 100,000 rows of 1,024 values
  takes 2.1 s instead of 13.3 s. terrio's allocator now lets the C library enlarge a large block
  without copying it, which helps every large buffer that grows in the Python package and in the
  `terrio` command on Linux (#2356).
- `terrio.pyogrio.read_dataframe` and `read` take less time to read date-time columns: about 1
  instead of 9 µs a value. A GeoParquet file of 1,000,000 rows with four columns, one of them dates,
  takes 5.5 s instead of 13.2 s (#2359).
- GeoTIFFs whose samples take 1 to 31 bits (`NBITS`), such as 1-bit masks and 12-bit imagery, are
  read 2.3 to 3.9 times faster in the Deflate and LZW files measured. Large LZW GeoTIFFs of Float32
  are read in 2 to 5% less time with 4 threads. Pixels are unchanged and memory is no higher
  (#2361).
- `terrio.pyogrio.read_dataframe` and `read` read the lists of reals of a GeoParquet file, such as
  embeddings, without turning them into JSON text and back: a table of 1,000,000 rows with 64 values
  each takes 7.3 s instead of 10.1 s and 1.9 GB of memory instead of 3.8 GB, one of 100,000 rows
  with 1,024 values 2.8 s instead of 5.0 s and 1.1 GB instead of 3.1 GB. An infinite value in a list
  is kept; it was read as NaN (#2362).
- A raster PMTiles archive opens from its header and one tile, in every binding. The opening listed
  all the tiles of the highest zoom level first, which reads every directory; in terrio-js it then
  downloaded the tiles too. A 53 MB archive now opens in a web page with 131 KB instead of 45 MB,
  and Mapterhorn's archive of the world (355 GB) opens in one second, where it was still not open
  after 100 (#2388).
- `terrio warp` takes less time on rasters with nodata, and when it writes the same data type it
  reads. The output is unchanged (#2404).
- Rasters are written to netCDF in about a quarter less time (Float32, 6144 x 6144: 268 to 202 ms).
  ENVI, EHdr, ERS, IDRISI and SAGA files take the same path (#2411).
- `terrio translate` of 8-bit and 16-bit rasters to GeoTIFF or Zarr takes 32 to 74% less time
  (UInt8, 6144 x 6144, one thread: 167 to 45 ms; UInt16 in 4 bands, four threads: 439 to 303 ms),
  and translating to a GeoTIFF or COG takes less memory (226 to 165 MB for a Float32 raster)
  (#2412).
- Reading a local FlatGeobuf file a batch at a time (`rasterize`, `buffer`, `convert`, `simplify`)
  allocates 1 MiB less memory: the file is read through one buffer, not two (#2417).
- Reading a whole tiled GeoTIFF in LZW holds one tile less in memory for each thread: tiles already
  copied to the output are kept only for the codecs that decode the next ones into their buffers
  (#2419).
- `calc` takes less CPU and memory: the steps of an expression share the buffers of their
  intermediate results, which are kept from one part of the raster to the next (#2422).
- GeoParquet, FlatGeobuf and GeoPackage files are read with less memory, and GeoParquet files with
  GeoArrow polygons in less time: features and the rings of polygons are passed on without copies of
  their lists (#2426).
- Resampling a raster with a convolution or average method takes up to 4% fewer instructions: the
  exact nodata value of 64-bit integers is looked up once for each block, not for each pixel of
  every data type (#2428).
- Resampling a raster writes each block straight into the output, in its data type. Reducing a 6144
  × 6144 raster to half its size with `terrio translate` and 4 threads took 15 to 36% less time and
  25 to 33% less memory without a change of data type, with the same pixels (#2444). The `average`
  method then takes a further 9 to 25% less time, `rms` 8 to 11%, and `bilinear` and `mode` 2 to
  11%, with up to 26% less peak memory on small rasters: averages are stored a few rows at a time
  (#2447).

### Documentation

- The xarray guide shows how to get one zonal value from several dates, and how to weight the pixels
  of a grid in degrees by their area (#2180).
- The documentation has a guide to feeding models: image patches from GeoTIFFs with a PyTorch
  `DataLoader`, time series from STAC items, and embeddings from GeoParquet, with the number of
  workers, threads and the cache size to use (#2320).
- Links the docs to [tutorials.terrio.dev](https://tutorials.terrio.dev), which will have a page for
  each of the terrio videos on the TerraPipe channel: a "Video Tutorials" entry in the navigation,
  and a link at the end of Getting Started (#2360).

## 0.15.0 (2026-12-18)

### Breaking changes

- **Breaking (Rust API):** WebP, the wbprojection CRS fallback and the planar vector geometry
  operations are now behind the `webp`, `crs-fallback` and `vector-ops` cargo features. All three
  are on by default, so default builds are unchanged; a build with `default-features = false` that
  uses them must add them to its `features` (#2001, #2011, #2062).
- **Breaking (Rust API):** `ParquetOptions::write_covering_bbox` is an `Option<bool>` (it was a
  `bool`): `None`, the default, is `AUTO`, and `Some(true)` and `Some(false)` are the former values.
  `ParquetOptions` also has a new `use_parquet_geo_types` field; build it with
  `..Default::default()` (#1963).
- **Breaking (Rust API):** `GeoError` has a new variant, `UnsupportedWkbType`, which an exhaustive
  `match` has to handle (#1958).
- **Behavior:** in Python, WKB of a known but unsupported geometry type (Triangle, TIN,
  PolyhedralSurface) raises `terrio.UnsupportedError` instead of `terrio.InvalidDataError`. Both are
  `ValueError`s (#1958).
- **Behavior:** `terrio.translate` in Python writes what `terrio translate` writes: a COG copies its
  source's overviews instead of computing them again, and a format that cannot hold a dataset mask
  refuses a masked source instead of dropping the mask (#2061).
- **Behavior:** `terrio.mosaic(paths, dst)` in Python to a lossless GeoTIFF returns a `Raster`
  opened lazily on `dst`, so `dst` has to stay in place while it is used (#2079).

### Features

- `terrio.rio.crs.CRS` now exposes `axis_info` (`list[Axis]`, with `name`, `abbrev`, `direction`,
  `unit_name`, and `unit_conversion_factor`) and Rust `SpatialRef` exposes `axes()` / `AxisInfo` for
  every CRS terrio knows, including dynamic CRSs (such as EPSG:4322) that have no PROJJSON export.
  `to_projjson()` also preserves EPSG's Northing/Easting axis order for polar CRSs EPSG:5482,
  EPSG:32661, and EPSG:32761, and retains the third ellipsoidal height axis (and Northing/Easting
  order) for 3D projected CRS EPSG:9895 (#1959).
- `terrio-crs` 0.5.0 adds `SpatialRef::axes`, `SpatialRef::axes_for_definition` and `AxisInfo`, and
  fixes the axis order of EPSG:5482, 32661 and 32761 and the axes of EPSG:9895 in PROJJSON (#1959).
- GeoParquet writers now accept GDAL's `USE_PARQUET_GEO_TYPES=NO|YES|ONLY` layer creation option
  (default `NO`) across Rust (`ParquetOptions`), CLI/MCP (`--lco`), Python (`options`), and
  JavaScript/WASM (`creationOptions`), and `WRITE_COVERING_BBOX` now accepts `AUTO` (default: writes
  the covering bounding-box column unless `USE_PARQUET_GEO_TYPES=ONLY`). With `YES` or `ONLY`, WKB
  geometry columns are written with the Parquet `Geometry` logical type (omitting `crs` for WGS 84 /
  OGC:CRS84 and carrying PROJJSON for other CRSs) and per-row-group `geospatial_statistics` (X/Y/Z/M
  bounds and sorted ISO WKB type codes), while `ONLY` omits GeoParquet `geo` key-value metadata and
  lets readers prune row groups without a covering column. terrio's feature and Arrow GeoParquet
  readers also now recognize files annotated only with Parquet `Geometry` / `Geography` logical
  types without `geo` metadata (#1963).
- Python now exposes a reusable `terrio.Transformer(src_crs, dst_crs, *, s_coord_epoch=None,
  t_coord_epoch=None, allow_ballpark=None, only_best=False, promote_to_3d=False)` class with
  `transform_wkb(wkb, *, srid=None)`, `transform_geometry(geometry)`, `inverse()`, `src_crs`,
  `dst_crs`, and `is_identity`. Building the coordinate operation once avoids repeated CRS parsing
  and operation setup when streaming geometries one by one, giving a ~17-19x speedup over repeated
  scalar `reproject_wkb` calls while preserving circular arcs, Z/M coordinates, GeoArrow CRS
  metadata updates, and identity fast paths (#1964).
- An experimental R package, under `r/`, is built on core terrio with savvy and needs no system
  libraries. It reads and writes rasters (COG included, with lazy windowed reads and overviews) and
  vectors, reprojects, crops and masks, computes zonal statistics and terrain products, and converts
  to and from `terra` and `sf`. `tr_ext()` and `tr_crs()` give the extent and CRS summary that core
  computes. For now it installs only from a full repository checkout (`R CMD INSTALL r`) (#1950,
  #1978, #2030).
- `interlis-import --ili2db --models` writes the whole GeoPackage that `ili2gpkg` 5.3.1 creates for
  a model, its system tables besides the class tables, so `ili2gpkg` can use the file. It covers
  classes whose attributes are texts, numbers, booleans, dates, date-times or times, and accepts
  models with constraints and `TRANSIENT` attributes, which it refused (#1883, #2056).
- `terrio.xarray.open_stac` has a new option, `merge_days=True`, that makes one time step of the
  items of each day, such as the Sentinel-2 tiles of one satellite pass (#1974).
- `terrio.xarray.open_stac` puts bands of several pixel sizes in one cube: `open_stac(items, ["red",
  "swir16", "scl"])` on Sentinel-2 gives a cube of 10 m, with the 20 m bands resampled to it. It
  also takes a `resolution` coarser or finer than the items' pixels, such as `resolution=60`: each
  file is read from its coarsest overview whose pixels are not larger, and resampled onto the cube's
  grid with `resampling`. Before, any resolution but the items' own was an error (#1985, #1996).
- A raster is written as a Zarr store straight to S3, to an S3-compatible service
  (`AWS_S3_ENDPOINT`) or to Azure Blob Storage, without a local copy, with overviews if asked:
  `terrio convert dem.tif s3://bucket/dem.zarr --co OVERVIEW_LEVELS=AUTO`, `Raster.write`,
  `terrio.rio.open(..., "w")` and `to_raster` of an xarray or dask array (#1982, #1987).
- Icechunk repositories on a server or an object store (HTTP(S), `s3://`, `gs://`, `az://` and
  GDAL's `/vsi` names) are opened and read in place, as local ones are: `terrio info
  s3://bucket/dem.icechunk`, or `ZARR:"s3://bucket/path"` for a repository whose name does not end
  in `.icechunk`. Chunks that are parts of files outside the repository (virtual chunks, as
  VirtualiZarr writes them for netCDF, HDF5 and TIFF files) are read when the files are on S3,
  Google Cloud Storage, Azure or an HTTP server; they were an error (#1995, #2004).
- A branch, a tag or an earlier commit of an Icechunk repository can be opened, named as in GDAL
  3.14: `ICECHUNK:s3://bucket/dem.icechunk?branch=dev`, `ICECHUNK:dem.icechunk?tag=v1` or
  `ICECHUNK:dem.icechunk?snapshot=K605T345WYHRPDVZS240`, locally or on a server. Without one of
  them, the last commit of `main` is read, as before (#1998).
- WebP is now a cargo feature, `webp`, on by default. It covers the WebP raster driver, WebP tiles
  of GeoPackage, MBTiles, PMTiles and tile folders, and WebP-compressed GeoTIFF/COG chunks, read and
  written. A build with `default-features = false` leaves out image-webp and webp-rust (and the
  `tiff` crate's WebP), and anything that meets WebP fails with "built without the `webp` feature"
  (#2001).
- `open_stac` takes one resampling method per band: `resampling={"scl": "nearest", "*": "bilinear"}`
  keeps the classes of Sentinel-2's `scl` and interpolates the other bands, in one call. `"*"`
  stands for the bands not named, which are nearest without it. A single method still applies to all
  (#2006).
- Zarr chunks with the byte shuffle of numcodecs are read, and in Zarr version 3 those compressed
  with zlib: the two codecs that most netCDF and HDF5 files have, so that stores pointing to such
  files open (such as VirtualiZarr's). They were refused: `Zarr codec 'numcodecs.shuffle' is not
  supported` (#2005).
- `terrio.xarray.open_stac(items, like=cube)` takes the grid of a DataArray or Dataset: its CRS,
  pixels, extent and `x`/`y` coordinates. Two sensors then share a grid, each with its own dates and
  bands: `landsat = open_stac(landsat_items, ["red", "qa_pixel"], like=sentinel2)` (#2009).
- Zarr version 3 arrays compressed with numcodecs' `pcodec` are read, such as those of the public
  ERA5 store in Icechunk (`s3://earthmover-icechunk-era5/icechunkV2`). They were refused: `Zarr
  codec 'numcodecs.pcodec' is not supported` (#2010).
- The wbprojection CRS fallback is now the `crs-fallback` cargo feature, on by default. Without it,
  terrio uses only terrio-crs's EPSG registry. A build with `default-features = false` leaves out
  wbprojection, along with terrio-crs's `wbprojection-fallback` and the second `thiserror` version
  wbprojection pulls in (#2011).
- GeoPackage and SQLite databases expose their stored tables, separately from vector layers and SQL:
  `terrio::gpkg_tables::GpkgTables` (Rust), `terrio gpkg-tables` (CLI and a read-only MCP tool),
  `terrio.open_gpkg_tables` (Python) and `GpkgTables` (JavaScript/WASM) list every table of the
  schema, including `gpkg_contents`, `gpkg_geometry_columns`, `gpkg_spatial_ref_sys`, extension
  tables, R-tree shadow tables and unregistered tables, and iterate a table's rows a page at a time
  with their SQLite storage classes (NULL, 64-bit signed integers, reals, text and blobs) rather
  than vector field types. Reads are bounded by explicit, configurable limits on schema bytes,
  stored record bytes, decoded row bytes, rows and total bytes, each failing with a clear
  `ResourceLimit` error (#2000).
- List fields read from GeoParquet/Parquet list columns, OGC API Features array properties and
  datasets read through the GDAL fallback now keep their OGR list type (`IntegerList`,
  `Integer64List`, `RealList`, `StringList`, `IntegerList(Boolean)`, `RealList(Float32)`), as
  GeoJSON, TopoJSON and GML lists already did, with values as JSON arrays of that type; Python's
  `Layer.list_types` and `VectorDataset.list_types` and the JavaScript dataset's `listTypes` expose
  them (#2002).
- GeoTIFFs and COGs are written straight to S3, to S3-compatible services and to Azure Blob Storage,
  from Rust, the command line, the MCP server and Python: `terrio convert dem.tif
  s3://bucket/dem.tif -f COG`, `terrio.write_raster(raster, "s3://bucket/dem.tif", driver="COG")`.
  They were refused (`only local outputs are supported`). `terrio.rio.open("s3://bucket/dem.tif",
  "w", driver="COG", ...)`, `terrio.rio.shutil.copy`, `terrio.GeoTiffWriter` and the `to_raster` of
  xarray, with dask too, write there as well, also files too large to be held in memory (#2049,
  #2055).
- Planar vector geometry operations backed by `geo`, `rstar` and `spade` are now behind the
  `vector-ops` Cargo feature, on by default. Builds with `default-features = false` leave out all
  three crates (27 packages and the duplicate `hashbrown` 0.16 version), reducing the minimal
  GeoTIFF dependency graph from 105 to 78 packages and the Parquet-only graph from 135 to 109
  packages (#2062).
- `terrio convert`, `terrio.write_vector`, `terrio.convert` and the Rust `write_vector`,
  `FeatureWriter` and `convert` now write a GeoParquet file straight to S3 (and S3-compatible
  services) or Azure Blob Storage: `terrio convert buildings.fgb s3://bucket/buildings.parquet`. The
  object is the file written to disk with the same options, and one that is there is replaced only
  once the new one is complete. Other vector formats are still refused for object stores (#2073).
- `.terrio.to_raster(path, region=...)` writes an array, a dask one block by block, into the chunks
  of an existing local Zarr store, as xarray's `to_zarr(region=...)` does: `region` is a dict of the
  array's dimensions to slices of the store (a dimension left out is written whole), or `"auto"`,
  which finds where the array's grid lies in the store's. The region must be made of whole chunks
  (whole shards in a sharded store), and the array must have the store's data type, nodata, CRS,
  grid and scale there; anything else is refused with a clear error before a chunk is written
  (#2075).
- Without `--overwrite`, `terrio create-raster` and `terrio pipeline` leave it to the store itself
  to refuse a GeoTIFF or COG upload to S3 or Azure when an object of that name exists, so one that
  appears after their own check is not replaced. Both create a Zarr store with credentials that list
  and write but do not read (#2054).
- Language bindings can now parse hillshade shading names with `Shading::parse`, compute a window's
  geotransform with `LazyRaster::window_geo_transform`, and rely on `open_vector` to apply
  `spatial_filter` before `skip_features` and `max_features` across local and in-memory drivers
  instead of post-filtering in binding code (#1949).
- Python's `crs_info` gains a `projjson` key. A CRS whose name contains an embedded NUL now reports
  a name and WKT that end at the NUL (for example `"Moll"` for a PROJJSON named `Moll\^@weide`),
  where it used to return the NUL inside them. `Raster.bounds` and the core's extent of a rotated
  raster cover all four corners of the grid. The extent and the CRS summary are computed in core
  (`Extent::from_geo_transform`, `LazyRaster::extent()`, `SpatialRef::summary()`) (#2025).

### Fixes

- Warped rasters now keep their band descriptions and units, as `gdalwarp` does. Before, only color
  interpretations were copied, so band names were lost in a warp (#1948).
- `force_to` (and `force_to_wkb(..., "LINESTRING")`) keeps a `MultiLineString` as a
  `MultiLineString` when its parts cannot all be joined into a single `LineString`, instead of
  returning a `GeometryCollection`. Connected parts are still merged in order, matching GDAL
  3.13.4's `OGRGeometryFactory::forceToLineString` (#1955).
- `terrio.xarray.open_stac(..., dst_crs=...)` no longer misses pixels at the edge of a reprojected
  item with the resampling methods that gather pixels (`average`, `mode`, `max`...), nor leaves out
  items and areas past the antimeridian (#1954).
- `make_valid` now repairs invalid curved geometries (`CurvePolygon`, `MultiSurface`,
  `CircularString`, `CompoundCurve`, and `MultiCurve`) by linearizing them before repair, instead of
  leaving them unrepaired and failing with `InvalidDataError`. Valid curved geometries (including
  valid curved members inside a `GeometryCollection`) are still returned unchanged with their arcs
  intact (#1956).
- Refused coordinate transformations (such as `only_best=True` missing a grid or
  `allow_ballpark=False`) no longer emit duplicate `UserWarning` messages alongside raising an
  exception, and all WKB-reading functions (`Geometry.from_wkb`, `Geometry.from_ewkb`, `wkb_to_gml`,
  `wkb_to_geojson`, `reproject_wkb`, `to_linear_wkb`, `to_curve_wkb`, `is_curved_wkb`, `wkb_bounds`,
  `to_multi_wkb`, `to_single_wkb`, `force_to_wkb`, and `wkb_to_ewkb`) now accept
  `warn_unclosed_ring=False` (default `True`) so callers that already validated an unclosed ring can
  operate quietly (#1960).
- `Geometry::from_wkb`, `Geometry::from_ewkb`, `Geometry::from_gpkg_wkb`, and the Python WKB helpers
  now distinguish recognized unsupported ISO/SQL-MM WKB geometry types (`PolyhedralSurface` 15,
  `TIN` 16, `Triangle` 17, `Curve` 13, `Surface` 14) from malformed bytes, returning
  `GeoError::UnsupportedWkbType` (`UnsupportedError` in Python) with the type code and name (for
  example `unsupported WKB geometry type 17 (Triangle)`). In Python these now raise
  `terrio.UnsupportedError` instead of `terrio.InvalidDataError`; both subclass `ValueError`, so
  `except ValueError` still catches them (#1958).
- `layer_algebra` erase (and other operations using polygon difference or multi-polygon
  normalization, including union, symmetric difference, identity, and update) now returns untouched
  input vertices at their exact floating-point coordinates, matching `clip`. Before, `geo`'s
  integer-grid quantization shifted untouched polygon corners by roughly 5 to 8e-10 of the
  coordinate extent (up to ~5 µm on a 10 km UTM square) (#1957).
- `translate` (Rust `translate_lazy`, `translate_lazy_to_file` and `translate_path`, the CLI and MCP
  `translate`, and the Python and JavaScript translations that use them) reads only the part that a
  window past its edge covers, for sources read by window (GeoTIFF, COG, PNG, JPEG, GeoPackage, HFA
  and VRTs of such sources) and Zarr stores. Before, a window that crossed the edge of the level
  read alone (`--overview N` or `NONE`) read the whole level, and with `--overview AUTO` a window
  past the raster's edge read the whole raster at full resolution. Over HTTP, a 256 x 256 window
  crossing the edge of a 4096 x 4096 UInt32 GeoZarr level took 67 MB and 1.9 s; it now takes 1.1 MB
  and 0.02 s. A window past the corner of an 8192 x 8192 raster took 269 MB and 342 MB of memory; it
  now takes 4.3 MB and 51 MB. The output is otherwise unchanged, except that a window inside an
  explicit level now keeps the source's GCPs, as the level read whole does (#1976).
- A Zarr store whose name is only dots before its extension (`...zarr`, `..zarr`) keeps its array in
  it. The array is named after the store's stem, here `..` or `.`, so it was written in the folder
  that holds the store, or over the store's own metadata; it is now named `data`, as for a store
  without a stem (#1980).
- Reprojecting a Web Mercator image with `average`, `max`, `sum` or another area method gives the
  right values in the pixels across longitude 180: only the parts of the image inside each pixel, on
  both sides of the line (#1981).
- `interlis-import --models` reads comments, explanations, signed numbers and the rest of the syntax
  as ili2c 5.6.3 does, so it accepts some models it refused (nested block comments, files with CR
  line ends) and refuses some it accepted, where ili2c reports a syntax error (such as an
  explanation where none belongs, or a malformed `LINE FORM`). A `!!` immediately followed by a line
  break comments out the next line too, as in ili2c (#1990).
- `open_stac` masks the missing pixels of float32 items whose nodata is not an exact float32, such
  as `-3.40282346638529e+38` or `-9999.9`, when it resamples them. They were taken as valid, and
  mixed into their neighbors by `bilinear` (#2014).
- A `.vrt` mosaic of remote files can be opened: their URLs are written unchanged. They were made
  absolute as local paths, so `https://host/a.tif` became `https:/host/a.tif`, or
  `/working/directory/https:/host/a.tif` when the `.vrt` was in another folder. The mosaic was
  written without an error, and opening it failed (#2032).
- `open`, `open_vector`, `list_layers` and `info` read a GeoJSON file over 100 MB at a URL, as
  `terrio convert` and GDAL do, instead of refusing it ("the response is larger than the 104857600
  bytes allowed") (#2048).
- In the Rust API, `open_vector` with a `spatial_filter` keeps only the matching features of a
  GeoJSON or STAC document at a `.json` or `.geojson` URL. It returned every feature before, and
  took `skip_features` and `max_features` from that unfiltered list (#2052).
- Zonal statistics of a remote raster use the credentials and HTTP headers set with `terrio.rio.Env`
  (or `with_options` in Rust) for every read. A VRT whose sources are behind a login failed with a
  403 in `terrio.zonal_stats`, unless they were set as environment variables (#2057).
- `terrio parquet-create-metadata` merges partitions written as Cloud Optimized GeoParquet, and
  writes no levels of detail (`geo.lod`) in `_metadata`. Partitions whose levels differ were refused
  with an error about their coordinate systems; those whose levels were equal gave a `_metadata`
  file with the levels of one partition, which are wrong for all of them (#2059).
- `terrio mosaic` to an output that is a link keeps the link and replaces the file it names, as the
  other commands do. A mosaic of sources that are resampled (several pixel sizes) replaced the link
  itself with a new file, and the file it named kept its old content (#2058).
- `terrio.translate(src, dst, ...)` in Python now writes the same file as `terrio translate` with
  the same options. A COG copies the overviews of a source that has them, or GDAL's virtual
  overviews of them when resized, windowed or retyped, as `gdal_translate -of COG` does. A GeoTIFF
  or COG keeps the source's dataset mask, and other formats refuse a masked source instead of
  dropping the mask. A source without a geotransform gives an output without one (#2061).
- `terrio.mosaic(srcs, dst)` in Python, given paths and a lossless GeoTIFF `dst` (named `.tif` or
  `.tiff`, and not an existing file the command writes in place), now writes the file `terrio
  mosaic` writes with the same options, reading the sources by windows and writing it a strip of
  rows at a time, instead of reading every source whole, building the mosaic in memory and writing
  it. A six-tile Sentinel-2 mosaic (20,982 x 30,978 UInt16) takes 10 to 35% less time and a quarter
  of the peak memory: 3.3 GiB to 0.8 GiB (DEFLATE), 3.8 GiB to 0.8 GiB (no compression). The
  `Raster` it returns is opened lazily on `dst` (as `terrio.dem`, `pansharpen` and the other
  operations that write by strips do), so `dst` has to stay in place. Its pixels are the mosaic's,
  as before, because only a lossless file streams. Other outputs, COG included, are still built in
  memory (#2079).
- In Rust, `http::request_response` stops retrying, waiting before a retry or following redirects
  once the parallel work around it cancels the request (#2081).

### Performance

- Whole reads of Zarr arrays on several threads are faster: the threads that decode a read's chunks
  now copy them into the result at the same time, instead of one after another. On 4 threads, whole
  reads of 16384 × 16384 arrays take 15 to 60% less time. Values and peak memory are unchanged
  (#1961).
- Zarr pyramids with averaged overviews (`OVERVIEW_RESAMPLING=average`) are written faster: the
  average runs on every thread instead of one, and each averaged row is written as soon as it is
  computed. On 4 threads, a 16384 × 16384 UInt16 pyramid took 6.7 s instead of 10.1 s with the first
  change, and the second takes a further 6 to 8% off, with 8 to 20% less memory. Values are
  unchanged (#1962, #1975).
- Zarr arrays stored with their bands last (rows, columns, bands) are read 2 to 7 times faster. On 4
  threads, a whole read of an 8192 × 8192 × 3 UInt16 array takes 0.29 s instead of 2.16 s with
  Blosc, and 0.46 s instead of 1.71 s with Zstandard. Values and peak memory are unchanged (#1967).
- Small reads of uncompressed Zarr arrays on the disk are faster: a window now reads only the rows
  it needs of a large chunk, not the whole chunk. On a Float32 array in chunks of 1024 × 1024, 256 ×
  256 tiles in random order are 3 times faster, and reading an image a row at a time about 30 times
  faster. Values and errors are unchanged (#1969).
- A warp of a source that declares nodata is faster where no pixel is missing: each chunk whose
  source window holds no invalid pixel is warped by the same kernels as a source without nodata. The
  output is unchanged (#1970).
- `terrio.xarray.open_stac` reads the files of one chunk at the same time when the chunk holds
  several time steps, so a reduction over time such as a median is faster (#1971).
- Reading a GeoPackage at a URL whose rows are longer than a page (detailed lines and polygons) no
  longer spends most of its time looking through the block cache: converting a 473 MiB file of
  60,000 lines of 380 points takes 28 s instead of 161 s (#1977).
- `to_raster` writes an xarray array to a new Zarr store about 3 to 5 times faster and without
  copying it whole: a 1 GB array took 4.1 GB of extra memory and now takes 0.1 GB. The files are the
  same (#1984).
- Nearest-neighbour reprojections of a region take 16 to 20% less processor time: `WarpedVRT`
  windows, `.terrio.reproject` on dask arrays, and `open_stac` with items in several coordinate
  systems. The pixels are identical (#1992).
- Lanczos warps in GDAL's sampling (`grid_invariant=False`, `TERRIO_WARP_GRID=GDAL`) are 1.5 to 1.8
  times faster, and are now faster than GDAL's. A 4096 × 4096 Float32 DEM reprojected from UTM to
  EPSG:4326 takes 2.51 s instead of 4.37 s on one thread (GDAL 3.12.2: 3.17 s), and 1.00 s instead
  of 1.49 s on four (GDAL: 1.25 s). The weights are now computed as GDAL's optimised Lanczos kernel
  computes them. A 3× reduction now gives GDAL's output bit for bit; 0.14.2 differed from it in
  99.8% of pixels. The default stable sampling keeps the windowed sinc's weights, and its output is
  unchanged (#1994).
- Window reads of local Zarr arrays are faster and use less memory when their chunks go through the
  block cache: a chunk the cache evicts gives its buffer to the next chunk read, instead of being
  freed. 64 random 1000 × 1000 windows of a Float32 array in chunks of 1024 × 1024 take 0.108 s
  instead of 0.145 s on one thread, with 5.7 times fewer page faults and a peak of 49 MB instead of
  86 MB. The bytes read and the values are the same (#1991).
- Bilinear and cubic reprojections in the default stable sampling take 20 to 33% less time. On a
  4096² Float32 UTM raster warped to longitude/latitude on one thread, bilinear drops from 1.57 to
  1.05 s and cubic from 1.86 to 1.44 s. A UInt16 source gains 12 to 15%. GDAL's sampling
  (`TERRIO_WARP_GRID=GDAL`) gains as well: Float32 bilinear 0.94 → 0.70 s, below GDAL 3.12.2's 0.83
  s. The pixels are identical (#2003).
- `calc` expressions with a float result and an integer output type now take 36 to 57% less time,
  with identical pixels. Examples are a scaled NDVI written as Int16 (`(A-B)/(A+B)*10000 --type
  Int16`), or a Float32 band scaled into Byte. A 4096² NDVI on one thread drops from 104 to 57 ms
  (#2007).
- `MultidimArray.read()` in Python gives numpy the values it decoded instead of copying them twice,
  for netCDF, HDF5 and Zarr arrays. A read held its result three times; it holds it once. The array
  is the same: native type, writable, its own memory (#2008).
- `open_stac` is faster when `nearest` enlarges a band by a whole number of pixels, such as the 20 m
  `scl` of Sentinel-2 in a 10 m cube: each pixel is copied, not warped. The results are the same
  (#2012).
- `.terrio.zonal_stats` of a dask cube computes only the chunks near a zone. With zones far apart,
  such as 40 polygons over a whole Sentinel-2 tile, it takes less than half the time. The results
  are the same (#2015).
- `to_raster` writes an array to a Zarr store on S3 or Azure faster: the next chunks are compressed
  and sent while the server answers for the last ones. The store is the same, byte for byte (#2016).
- `terrio.rio`'s `sample` reads each block once per group of 65,536 points, whatever their order,
  instead of one pixel at a time. 1,000 points scattered over a Sentinel-2 tile take 35 s instead of
  209 s for 50 remote images, with 7 GB downloaded instead of 32 GB. The values and their order are
  the same (#2019).
- `terrio.mosaic(srcs, "mosaic.vrt")` in Python reads only the headers of its sources, as `terrio
  mosaic` does. It downloaded and decoded every source whole before. The VRT is the same (#2023).
- A whole Zarr image read from a server takes less memory, most of all when its chunks are large (a
  16384² uncompressed Float32 image: 1.8 → 1.1 GB): each chunk is fetched into a buffer that a chunk
  before it left (#2024).
- `polygonize` uses 45% less memory and is about 10% faster. The polygons are the same (#2027).
- `list_layers` of a GeoParquet file reads its footer only, locally and by URL. It read and decoded
  the whole file to return the one name (#2031).
- Several threads reading windows of one sharded Zarr store from a server send fewer requests and
  are faster: the index of a shard is fetched once for all of them (512 tiles on 8 threads: 3.4 →
  2.4 s) (#2029).
- Reading a `.vrt` mosaic whose sources have a nodata value is up to 5 times faster, and converting
  one to a COG takes half the time. The pixels are the same. It also takes less memory, so a large
  read that was refused for lack of memory can now succeed (#2033).
- Opening a GeoJSON file at a URL takes about a quarter of the memory and half the time. The layer
  is the same (#2038).
- Windows of rasters read on several threads are faster when their values are kept, as in an xarray
  or training pipeline: 64 windows of 2000² from an uncompressed Float32 Zarr store take 0.32 s
  instead of 0.55 s on 4 threads (#2034).
- `open_vector` of a local GeoJSON file no longer holds the file's text in memory: the peak drops by
  about the size of the file. The layer is the same (#2035).
- `open_vector` of GeoJSON, and of CSV with WKT geometries, keeps less memory for lines and
  polygons: their coordinate lists no longer hold room for vertices that never come. The layers are
  the same (#2042).
- Converting a Zarr store to another is 1.6 to 3.1 times faster when the source's chunks are taller
  than the strips it is converted in, with less memory: each chunk is now read and decoded once
  (#2043).
- Under a memory limit of less than 1 GiB (a cgroup's), remote files kept open together now share
  the block budget by the files being read at once, not by all the open ones, and the files read
  least recently give their blocks back. Before, each file's share shrank with every file opened,
  down to 16 blocks, even for the one being read. Random 256² windows from 50 COGs kept open, read
  on one thread under 256 MiB, now take 11.2 s and 345 requests instead of 14.8 s and 455, as
  without a limit. The blocks the files cache together also stay within the budget as each read
  stores them, apart from those of files being read at that moment: on 8 threads (400 open readers)
  the read completes in 7.6 s and 192 MB where it was killed. This applies to every remote read
  (COG, Zarr, GeoParquet, FlatGeobuf) from Rust, the CLI and MCP, Python and JavaScript's native
  builds. Nothing changes without a limit, or with a limit of 1 GiB or more (#2040).
- Converting a Zarr store to another takes 13 to 48% less time: the threads of the pool now help
  decode its chunks while the output is written, where one thread decoded them alone (#2044).
- `open_vector` of a local FlatGeobuf file without a bbox takes about half the time on 4 threads and
  22 to 28% less memory. The layers are the same (#2047).
- GeoTIFFs and COGs over 16 MiB are sent to S3 and Azure in parts, up to eight at once, which takes
  about half the time from a machine near the store. Files over 5 GiB are sent too, also by `terrio
  vsi copy`. An upload that fails or is cancelled waits up to 10 s for the parts already sent before
  it is aborted, so that the abort removes them (#2060, #2068).
- A remote GeoPackage table larger than a few windows of the cache reads its index pages with the
  data, in the same request round, instead of one request each: converting a 627 MB table from a URL
  takes 12.7 s instead of 21.1 s, and the first 1,000 rows 1.2 s instead of 5.0 s (#2064).
- A remote read that needs many separate parts of a file sends up to 32 requests at once instead of
  8, unless the file's fastest response took under 4 ms, as from a server on the same machine or
  network. A window of an image stored band by band (`INTERLEAVE=BAND`) needs a part per band and
  row of tiles, about 28 for one window of a 12-band image, so it waited for several round trips
  (#2063, #2070).
- `open_stac` chunks that hold several time steps now start up to 48 more file reads at once,
  process-wide, beyond the 16 they shared, while these extra reads hold under 512 MiB. A cloud-free
  median over a whole Sentinel-2 tile (8 dates, 5 bands, read from Earth Search over the internet
  with 16 dask threads) takes 50 s instead of 67 s, with the same pixels (#2071).
- A remote GeoPackage table whose rows are a few pages long, written in order, is read a range of
  pages at a time instead of a request for each leaf and each row's overflow pages: converting a 294
  MB table of rows of about 20 KB from a URL takes 9.2 s instead of 69.4 s, and its first 1,000 rows
  1.7 s instead of 14.6 s (#2072).
- `buffer` works through a layer's features on the thread pool, as `clip` does, instead of one
  thread: a layer of polygons is buffered in 5.9 s instead of 27.4 s on 16 threads, a layer of lines
  in 9.4 s instead of 40.4 s, with the same output and memory (#2074).
- `terrio mosaic` (and every operation that writes a COG by strips) is about 35% faster on a 16-core
  machine: the overview block rows of a COG without a mask are computed on the thread pool, while
  the next strip is given, instead of by the writer's thread alone. The file is byte-for-byte the
  same; the peak memory goes from 0.94 to about 1.05 GiB (+11 to 13%) on the six-tile mosaic, one
  block row per overview level in flight (#2076).
- The overview levels of a Zarr store (`OVERVIEW_LEVELS` of `terrio convert` to Zarr, GDAL's
  `ovr_<N>x` or `LEVEL_GROUPS` layout) are built much faster: converting a four-band Sentinel-2
  UInt16 scene with nodata to a store with five overview levels takes 7.0 s instead of 12.9 s on 4
  threads (41.8 to 24.3 CPU-seconds, peak memory 291 to 189 MiB), and a Float32 elevation model 10%
  less; the store written is byte for byte the same (#2080).
- Sharded Zarr v3 stores (`SHARD_SIZE`) are now written in bounded memory, like unsharded ones.
  `terrio convert`, `translate` and `LazyRaster::write` write a sharded store one strip of whole
  shard rows at a time, overviews included, instead of reading the whole raster. A dask array
  written with `to_raster` is written one block of whole shards at a time. `ZarrWriter` takes
  sharded stores, and its new `block_shape` (also in Python as `ZarrWriter.block_shape`) gives the
  shard shape that blocks are made of. The stores are byte for byte the ones the whole write gives
  (#1952).

### Documentation

- The documentation shows how to read and write georeferenced arrays in an Icechunk repository (Zarr
  with commits, branches and tags) from Python, through xarray and the `icechunk` package (#1989).

## 0.14.2 (2026-12-15)

0.14.1 reached crates.io and npm only: a Windows-only test failure stopped its release before
PyPI, the GitHub release, Docker, Homebrew, AUR and COPR. 0.14.2 is the first release of 0.14.1's
changes on those channels, and fixes the tests that failed (#1929, #1944).

### Features

- `DataArray.terrio.to_raster("out.zarr")` and `Dataset.terrio.to_raster` of a dask array write a
  new Zarr store one block at a time as dask computes it, instead of holding the whole array in
  memory: a 16000 x 16000 float32 array in 2048-pixel chunks takes 1.5 s and 0.5 GB peak, instead
  of 4.3 s and 2.3 GB (#1897). With `SHARD_SIZE`, GCPs, RPCs, complex samples or a rotated
  transform, the whole array is still assembled before it is written.
- Zarr stores can be written with Zarr v3 sharding. The new `SHARD_SIZE` creation option (`--co`
  on `terrio convert`/`translate` and MCP, `creation_options` in Rust, Python and JavaScript) puts
  each level's `BLOCKSIZE` chunks into `sharding_indexed` shards, the `OVERVIEW_LEVELS` levels
  included, with the index at the end of each shard (`bytes` + `crc32c`) as zarr-python writes it.
  It takes one size for Y and X (`SHARD_SIZE=4096`), one per dimension, or named sizes
  (`y=8192,x=8192,band=4`). A store with 256² chunks in 4096² shards writes 256 times fewer
  objects; chunks holding only the fill value are left out, and an empty shard is not written. The
  native Zarr writer also applies the `BLOSC_*` options, validates `BLOSC_NUM_THREADS` as GDAL
  does and records `LZ4_ACCELERATION`, instead of warning that they are unsupported (#1932).
- `MULTISCALES_LAYOUT=LEVEL_GROUPS` writes a Zarr pyramid in the layout of the GeoZarr multiscales
  convention's examples and the EOPF Sentinel-2 products: every level, the full resolution
  included, in a child group named `0`, `1`, `2`, ... or by `MULTISCALES_LEVEL_NAMES` (for example
  `r10m,r20m,r60m`), so `xr.open_datatree` opens one node per level. The default,
  `MULTISCALES_LAYOUT=GDAL`, keeps the layout written until now. terrio opens either layout at the
  root, at full resolution, with the other levels as overviews (#1934).
- Converting to Zarr (`terrio convert`/`translate`, CLI and MCP; `terrio.convert` in Python;
  `LazyRaster::write` and `translate_lazy_to_file` in Rust) reads the source a strip of rows at a
  time, `OVERVIEW_LEVELS` included, instead of holding the whole raster and every overview in
  memory: a 16384² float32 GeoTIFF with `OVERVIEW_LEVELS=2,4,8` peaks at 325 MB instead of 3.7 GB.
  Each overview after the first is now resampled from the level above it rather than from the full
  resolution, so overviews other than `nearest` ones can differ from those written before. The part
  of an edge chunk past the array now holds the fill value (NaN for a v3 float raster without
  nodata, where it held 0), and chunks holding only the fill value are no longer written. UInt64
  and Int64 sources or outputs are still written whole, so their samples are stored exactly, as are
  sharded (`SHARD_SIZE`), masked and complex sources (#1940).

### Fixes

- Multi-threaded GeoTIFF and COG reads bound their queue of decoded tiles by batch size, instead
  of holding `workers * 2` full batches: on 16 or more cores a whole-image read held about 12 MiB
  more than the output buffer (#1936).
- Reading GeoJSON under a thread limit above 1 (`terrio.thread_limit(n)` in Python,
  `with_thread_limit` in Rust) no longer panics with `range end index … out of range` (#1941).
- Reads that choose a GeoZarr `multiscales` overview level themselves (`read_resampled` and
  `translate -outsize`, warps, pipeline `resize` and `clip`) sample it at its own
  `spatial:transform`. Before, a level offset by part of a pixel was sampled off by that offset
  (#1928).

### Performance

- `convert` to GeoTIFF or COG uses 25 to 45% less memory for most local sources, in about the same
  time, writing the same file: a 32768² UInt16 Zarr store converted to GeoTIFF on 4 threads peaks
  at 130 MB instead of 226 MB (#1935).
- Reading a whole contiguous (not chunked) HDF5 dataset in the machine's byte order is about 1.8
  times faster: 0.73 s instead of 1.34 s for a 1 GB Float32 file of three bands (#1943).

### Other changes

- `terrio::ops::raster_clip::bbox_window` crops to a bounding box as `gdal raster clip --bbox`
  does, for language bindings to call. The pipeline's raster `clip` step now also rejects inverted
  or non-finite bboxes and a bbox that snaps to no whole pixel (#1946).

## 0.14.1 (2026-12-15)

### Breaking changes

- **Breaking (JavaScript):** the threaded and memory64 modules are now npm packages of their own,
  `terrio-js-threads` and `terrio-js-memory64`, at terrio-js's version, so that terrio-js is again
  under the 150 MB per package that jsDelivr serves (0.14.0 was 168 MB unpacked). terrio-js names
  both as optional dependencies, so `npm install terrio-js` installs them, and `terrio-js/threads`
  and `terrio-js/memory64` re-export them. Their `.wasm` files moved:
  `terrio-js/threads/terrio_bg.wasm` is now `terrio-js-threads/terrio_bg.wasm`, and
  `terrio-js/memory64/terrio_bg.wasm` is `terrio-js-memory64/terrio_bg.wasm`. A page that loads
  terrio-js from a CDN without a bundler must map both names in an import map (see the JavaScript
  guide); without it, `terrio-js/load` falls back to the single-threaded module and `onFallback`
  reports why. Installed with `--omit=optional`, `load` falls back the same way, a direct import of
  `terrio-js/threads` or `terrio-js/memory64` fails, and a bundled app that uses `terrio-js/load`
  fails to build (#1894, #1898).

### Features

- `.terrio.reproject` and `.terrio.reproject_match` of a dask array return a dask array: each chunk
  of the result reads the source pixels it needs and is warped when computed, instead of the whole
  array being loaded first. The pixels are those of the same array in memory. `chunks=` sets the
  result's chunks (by default, the size of the source's) (#1887).
- `terrio.xarray.open_stac(items, assets, ...)` opens STAC items as a lazy `(time, y, x)` `Dataset`,
  one variable per asset, read window by window from local files or remote COGs as dask computes it.
  Items must share one CRS and pixel lattice, as the Sentinel-2 tiles of one UTM zone do (#1912).
- GeoParquet writes with `COMPRESSION=ZSTD` work in every build, the WebAssembly package included:
  builds without the `libzstd` feature compress ZSTD pages in pure Rust. They were refused before.
  Without `libzstd`, a `COMPRESSION_LEVEL` outside -7 to 4 is written at the nearest of them
  (#1913).
- `SpatialRef::vertical_axis()` gives the metres per unit of heights, the direction (`down` for
  depths) and the EPSG code (when known) of a CRS's vertical CRS, as PROJ 9.9.0 reads it, from EPSG
  codes, `A+B` codes, WKT 1 and 2, ESRI `VERTCS`, PROJJSON and PROJ strings; `None` for a CRS
  without one. This is new terrio-crs API, which ships on crates.io in the next terrio-crs release
  (#1910).

### Fixes

- Writing a raster to an existing GeoPackage that holds other layers now warns, naming the layers
  lost. The whole file is still replaced, as GDAL does (#1855).
- Remote range reads now wait as long as the server asks: the `Retry-After` header of a 429, 500,
  502, 503 or 504 response, up to 60 seconds, is the shortest wait before a retry. They ignored it
  and gave up after 3.5 seconds by default (#1879).
- A VRT opened through a Windows path with a doubled slash after the drive, such as
  `C://data//out//warped.vrt`, now finds its relative sources next to it. The path was taken for a
  URL because it contains `://`, so the sources were looked for in a parent directory (#1880).
- A raster command that fails while writing a GeoTIFF or COG over an existing file now leaves that
  file and its `.aux.xml` as they were, instead of deleting them: the new file is written beside the
  old one and replaces it in one step once complete (#1863). A vector conversion that fails while
  streaming GeoJSON, GeoJSON text sequences, CSV, GeoPackage or GeoParquet over an existing file
  does the same (#1888).
- Reading a GeoPackage or MBTiles file with a pending write-ahead log (a non-empty `-wal` file) now
  fails in every command and reader. `info`, `sql`, `buffer` and others returned the rows without
  the latest changes, with exit code 0, while `convert` and `check` refused the file (#1877).
- `warp` now refuses a resolution that is NaN, infinite or negative, and an output of 2,147,483,647
  pixels or more on a side. A tiny resolution aborted the process, Python included; a NaN or
  infinite one wrote a 1 x 1 raster; a negative one never returned from Python (#1878).
- The multidimensional writers (`MultidimDataset.write`, `mdconvert`, `mdmosaic`,
  `NetcdfWriter.create`, `mdcreate`) and the writers that stage output in, or create, the
  destination's directory (`raster_index`, `vector_index`, `xyz`, `raster_tiles`, `retile`,
  `partition`) refuse a destination that is not local before they validate, stage or create
  anything, as the raster and vector writers do. An `s3://`, `gs://`, `az://`, `http(s)://`,
  `/vsis3/`, `/vsicurl/`, archive member or `/vsisubfile/` destination was written as a local path
  under the working directory. Every writer also refuses an `s3://` or `az://` destination with
  userinfo, which it wrote as a local path, and errors name the destination without its userinfo,
  query and fragment (#1859).
- Errors that quote a service's reply (from a refused `vsi_write`, `vsi_copy`, `vsi_move`,
  `vsi_sync` or `vsi_delete` on a remote object, or a refused OGC API Features or STAC request) now
  show the object keys and URLs only up to their `?` or `#`. A reply that repeated a presigned key
  such as `s3://bucket/dem.tif?X-Amz-Signature=...` had its query shown in the error (#1861).
- Several `--append` or `--overwrite` runs on the same vector file or tile archive at the same time
  no longer lose features: one runs at a time, and another started meanwhile fails without changing
  the file. Each used to report success while the last to finish dropped what the others added
  (#1876).
- GeoZarr `multiscales` overview levels are georeferenced at their own `spatial:transform` (or
  `spatial:bbox`) instead of the full resolution's transform scaled to their size, so a level offset
  from the full resolution is read, windowed and copied by `translate -ovr` at its true position
  (#1904).
- A GeoZarr store whose `proj:code` terrio cannot resolve reads its CRS from the `proj:epsg`,
  `proj:wkt2` or `proj:projjson` beside it, and an unreadable `proj:wkt2` gives way, with a warning,
  to a `proj:projjson` or a group's CRS. Before, the lookup stopped there, so the array read with no
  CRS, an unknown one, or one from a group above it (#1908).

### Performance

- `WarpedVRT` reads, and `terrio.rio.warp.reproject` of a dataset band, are faster for regions of at
  least 128 output rows and 32 columns with nearest, bilinear, cubic, cubic spline or Lanczos
  resampling: a bilinear read of a whole 8,000 x 8,000 source takes 4.1 s instead of 33 s on 4
  cores. The pixels are unchanged (#1864).
- `.terrio.reproject` and `.terrio.reproject_match` of an array in memory warp from the source
  pixels the result needs, copied once, instead of copying the whole array into a terrio raster and
  the result back; the pixels are unchanged (#1893). For a dask array they build the graph faster:
  0.25 s instead of 0.70 s for a 16000 x 16000 array in 2048-pixel chunks on 4 cores (#1915).
- With GDAL 3.13's resampling rule (`TERRIO_GDAL_COMPAT=3.13` or `kernel_version="3.13"`), bilinear
  and cubic warps at about the source's resolution are faster with the same pixels: a 16000 x 16000
  float32 reprojection from UTM to EPSG:4326 takes 6.1 s instead of 8.1 s on 4 cores. With the
  default GDAL 3.12 rule this case is no faster (#1914).

### Other changes

- The playground loads terrio-js 0.14.0 (was 0.13.1) from unpkg instead of jsDelivr, which refused
  the 168 MB package, and a failed load no longer stays cached, so the next operation retries it
  (#1890).

## 0.14.0 (2026-12-14)

### Breaking changes

- **Breaking (Rust API):** `parquet` and `arrow-*` are 60.2.0 (were 58.4.2), so the re-exported
  `terrio::arrow::arrow_array` and `terrio::arrow::arrow_schema` types follow arrow 60:
  `Schema::metadata()` and `Field::metadata()` return `&arrow_schema::Metadata` instead of
  `&HashMap<String, String>`. Python, CLI and WebAssembly users are unaffected (#1644).
- **Breaking (Rust API):** `ShapefileOptions` has a new `pub encoding: Option<String>` field and no
  longer implements `Copy`; build it with `..Default::default()` and clone it where it was copied
  (#1645).
- **Behavior:** the `SHAPE_ENCODING` setting now overrides the encoding a shapefile's `.cpg` or
  `.dbf` language driver id declares, as GDAL 3.13.3 does, instead of applying only when neither
  declares one; the new `ENCODING` open option sets it per read (#1645).
- **Behavior:** Zarr's `BLOCKSIZE` creation option was ignored and is now applied and checked: a
  `BLOCKSIZE` with one value, or with a count other than 2 (one band) or 3 (several bands), is
  refused, as GDAL 3.13.3 refuses it (#1769).
- **Behavior:** a Zarr store without georeferencing now spans (0, 0) to (width, height), as an
  ungeoreferenced GeoTIFF does; before, it spanned (0, height) to (width, 2 x height).
  `terrio.convert` writes no geotransform for a source without one, as the CLI and `gdal_translate`
  do (#1738).
- **Behavior:** `Raster.has_transform` returns `bool` (it was `bool | None`), and `terrio.rio.open`
  keeps a real `Affine(1, 0, 0, 0, -1, height)` geotransform instead of replacing it with
  `Affine.identity()` and marking the dataset unreferenced (#1638).
- **Behavior:** a COG written from a GeoTIFF or COG with overviews copies them, as `gdal_translate
  -of COG` does with `OVERVIEWS=AUTO`, instead of computing them again with cubic resampling; pass
  `--co OVERVIEWS=IGNORE_EXISTING` for the previous behavior (#1608).
- **Behavior:** GeoParquet files written by terrio have Float32 covering bbox columns, as GDAL
  writes them (they were Float64), rounded outward so each box still contains its geometry (#1805).
- **Behavior:** JPEG output (JPEG files, JPEG-compressed GeoTIFF and COG tiles) comes from terrio's
  own baseline encoder, which follows libjpeg-turbo's pipeline, so its bytes differ from earlier
  releases' (files are slightly smaller) (#1657).
- **Behavior:** COG and GeoTIFF writes, and the other native raster writers, warn on a creation
  option they do not recognise instead of ignoring it silently (#1713, #1751).
- **Behavior:** INTERLIS 2.3 XTF elements may nest 128 levels deep (was 256), so that deeply nested
  structures stay within a 1 MiB thread stack in unoptimized Windows MSVC debug builds; deeper files
  fail with `elements nest deeper than 128 levels` (#1667).

### Features

- Terrio reads INTERLIS 2.3 transfer files (XTF) without their `.ili` model: one layer per class or
  association and one feature per object, from a path or from memory, with surfaces, lines and
  points as geometry. First step of #1630 (#1631).
- `terrio convert` and `open_layers` now read INTERLIS XTF files as a stream, so converting a
  municipal transfer no longer holds it in memory. Layers with no geometry type and no CRS now also
  stream into a multi-layer GeoPackage (#1651).
- `terrio interlis-import` writes an INTERLIS 2.3 transfer file (XTF) as a GeoPackage that keeps its
  relations, also from Rust (`import_interlis_gpkg`), Python (`import_interlis_gpkg`) and JavaScript
  (`importInterlisGpkg`) (#1678).
- `terrio interlis-import --models PATH` types the GeoPackage columns of an INTERLIS 2.3 import with
  the `.ili` models: integer, real, boolean, date, date and time, text, and JSON for structures and
  lists. A class of the models with no objects in the file becomes an empty table. It is also
  available from Rust, Python (`models=[paths]`) and JavaScript (`importInterlisGpkg(bytes, epsg, {
  "name.ili": bytes })`) (#1766).
- `interlis-import --ili2db --models` writes the tables of classes with text attributes as
  `ili2gpkg` declares them (`T_Id`, `T_basket`, `TEXT(n)`, `NOT NULL`, the foreign key and its
  index), without Java. It is the first step of the ili2db layout: the tables are empty and there
  are no `T_ILI2DB_*` system tables yet. It is available in the CLI (not in restricted MCP calls,
  which refuse `--models`), Rust (`import_interlis_ili2db`, `import_interlis_ili2db_bytes`), Python
  (`import_interlis_gpkg(..., ili2db=True)`) and JavaScript/WASM (the fourth argument of
  `importInterlisGpkg`). Without the option the output does not change (#1846).
- Added native RFC 49 circular-arc curve geometry support (`CircularString`, `CompoundCurve`,
  `CurvePolygon`, `MultiCurve`, and `MultiSurface`, with XY/XYZ/XYM/XYZM coordinates) across the
  pure-Rust vector model, WKB/WKT, GeoPackage (with `gpkg_geom_*` `gpkg_extensions` registration and
  exact circular-arc R-tree bounds), GML 3.2 / XPlanGML, INTERLIS 2.3 `ARC` segments, GeoParquet
  WKB, control-point-preserving reprojection, `set-geom-type` (`--curve`, `--linear`, `--multi`,
  `--single`, `--geometry-type`), Python, JavaScript/WebAssembly, and the optional GDAL backend
  (#1802).
- Single GML 3.2 geometry elements can now be parsed and formatted directly across Rust
  (`Geometry::from_gml`, `Geometry::from_gml_with_options`, `Geometry::to_gml`,
  `Geometry::from_wkt`), Python (`terrio.Geometry`), and JavaScript/WebAssembly (`Geometry`), with
  controls for `gml:id`, namespace declaration, `srsName` format (`SHORT`, `OGC_URN`, `OGC_URL`),
  coordinate axis swapping, and `CompoundCurve` encoding. GML layer writing also accepts
  `COMPOUND_CURVE=COMPOSITE_CURVE|CURVE` and `SRSNAME_FORMAT=SHORT|OGC_URN|OGC_URL` via
  `VectorWriteOptions::gml`, `terrio convert --lco`, and Python/JS write options so `CompoundCurve`
  geometries and curved polygon boundaries can be emitted as a single `<gml:Curve>` with
  `<gml:segments>` instead of `<gml:CompositeCurve>` (#1809).
- Single geometries can now be parsed and formatted as GeoJSON and JSON-FG (preserving
  `CircularString`, `CompoundCurve`, `CurvePolygon`, `MultiCurve`, and `MultiSurface` with
  descriptive validation errors), encoded/decoded as PostGIS EWKB with optional SRID, promoted or
  unwrapped between single-part and multi-part types while preserving circular arcs, and reprojected
  directly across Rust (`Geometry::from_geojson`, `Geometry::to_geojson`, `Geometry::to_jsonfg`,
  `Geometry::to_ewkb`, `Geometry::from_ewkb`, `Geometry::to_multi`, `Geometry::to_single`,
  `Geometry::force_to`, `Geometry::reproject`, `Transformer::transform_geometry`), Python
  (`terrio.Geometry` plus WKB-in/WKB-out functions `gml_to_wkb`, `wkb_to_gml`, `geojson_to_wkb`,
  `wkb_to_geojson`, `reproject_wkb`, `to_linear_wkb`, `to_curve_wkb`, `is_curved_wkb`, `wkb_bounds`,
  `to_multi_wkb`, `to_single_wkb`, `force_to_wkb`, `wkb_to_ewkb`), and JavaScript/WebAssembly
  (`Geometry`) (#1816).
- GeoParquet output takes GDAL's Parquet layer creation options `COMPRESSION`
  (`NONE`/`UNCOMPRESSED`, `SNAPPY`, `GZIP`, `BROTLI`, `ZSTD`, `LZ4_RAW`, `LZ4_HADOOP`),
  `COMPRESSION_LEVEL` and `ROW_GROUP_SIZE`, with `terrio convert --lco`, the `options` of the Python
  and JavaScript writers (and so the MCP tool), and `VectorWriteOptions::set_creation_options`.
  Names are case-insensitive; an unknown compression, a `ROW_GROUP_SIZE` that is not a positive
  integer, a level out of range or given to a codec without levels (Snappy, none, LZ4), or a name no
  writer of the output takes is an error (a GeoParquet output accepts and ignores CSV's and
  GeoJSON's names, as other formats do, so one options map can serve several formats). Defaults are
  unchanged (Snappy, 65,536-row groups). `ZSTD` is written only by builds with the `libzstd` feature
  (`parquet/zstd`); without it the option is refused with an `Unsupported` error before any output
  file is created (an existing output is left as it was). Part of #1274 (GeoParquet item):
  compression and row group size; GeoArrow encoding, sort and covering-bbox options remain (#1803).
- GeoParquet output takes GDAL's `GEOMETRY_ENCODING` layer creation option: `WKB` (the default) or
  `GEOARROW` (alias `GEOARROW_STRUCT`), GeoArrow's native encoding of GeoParquet 1.1 with the
  coordinates in a struct. Set it with `terrio convert --lco GEOMETRY_ENCODING=GEOARROW`, the
  `options` of the Python and JavaScript writers, or `VectorWriteOptions::set_creation_options`. The
  `geo` metadata names the column's type (`point`, `polygon`, ...) as GDAL's does, with the same
  `geometry_bbox` covering column and bounds as WKB output (#1815).
- GeoParquet output takes GDAL's Parquet layer creation options `GEOMETRY_NAME` (default `geometry`,
  also the `primary_column` of the `geo` metadata), `WRITE_COVERING_BBOX` (YES by default; NO leaves
  out the covering column and its `geo` metadata) and `COVERING_BBOX_NAME` (default `<geometry
  name>_bbox`), through `terrio convert --lco`, Python and JavaScript `options` and
  `VectorWriteOptions::set_creation_options`. Column names, file schema and `geo` metadata equal
  GDAL 3.13.3's (#1835).
- GeoParquet output takes GDAL's `GEOMETRY_ENCODING=GEOARROW_INTERLEAVED` through `terrio convert
  --lco`, Python and JavaScript `options` and `VectorWriteOptions::set_creation_options`: a native
  GeoArrow column of the features' one geometry type whose vertices are fixed-size lists of 2 (x,
  y), 3 (Z) or 4 (Z and M) doubles instead of a struct. The `geo` metadata names `geoarrow.point`,
  `geoarrow.polygon` and so on, as GDAL 3.13.3 writes them, and the values equal GDAL's. terrio now
  also reads GDAL's interleaved files (their `geo` encoding carries the `geoarrow.` prefix) (#1837).
- GeoParquet output takes GDAL's `SORT_BY_BBOX=YES` layer creation option (`terrio convert --lco
  SORT_BY_BBOX=YES`, Python and JavaScript `options`, `VectorWriteOptions::set_creation_options`).
  The rows are written in the Hilbert order of the centres of their bounding boxes (the code of
  `terrio vector sort`), so each row group covers a compact area and a bounding-box read skips most
  of them. Values, CRS, `geo` metadata and the covering column are those of an unsorted write; only
  the order of the rows changes. The whole layer is held in memory to be sorted, and a conversion is
  refused with a resource-limit error once the features read would take more than the memory the
  process can use (#1828).
- FlatGeobuf output takes GDAL's layer creation options `SPATIAL_INDEX` (`YES` by default; `NO`
  writes no packed R-tree, declares an index node size of 0 and keeps the features in input order),
  `TITLE` and `DESCRIPTION` (the header's `title` and `description`; an empty value leaves them
  out), through `terrio convert --lco`, Python and JavaScript `options` and
  `VectorWriteOptions::set_creation_options`, for whole and streamed writes. Features and index
  bytes equal GDAL 3.13.3's for each option. Part of #1274 (the FlatGeobuf, GeoPackage line:
  "terrio's writers take no options"); `TEMPORARY_DIR` is not taken (#1839).
- terrio's Zarr writer now writes `COMPRESS=BLOSC` (with GDAL's `BLOSC_CNAME`, `BLOSC_CLEVEL`,
  `BLOSC_SHUFFLE` and `BLOSC_BLOCKSIZE`) in Zarr v2 and v3, `COMPRESS=LZ4` (with `LZ4_ACCELERATION`)
  in Zarr v2, and chunk sizes from GDAL's `BLOCKSIZE`, from `write_raster(driver="Zarr",
  options=...)`, `terrio convert -f Zarr --co ...` and the Rust API. Their bad values are refused
  before anything is written. The Blosc and LZ4 chunks are written by pure-Rust encoders, with no
  new dependency, and read back by terrio, GDAL 3.13.3 and zarr-python (#1769).
- Scripts and pipelines written for GDAL's `BIGTIFF` option now get the file format GDAL would
  choose, and an explicit `BIGTIFF=NO` is honoured. Before this change, terrio ignored `NO` and
  `IF_SAFER`, treated any other value as `IF_NEEDED`, and accepted typos. A conformance suite
  against GDAL 3.13.3 shows the same format choice in 32 of 33 cases, including files over 4 GiB.
  The 33rd differs on purpose: terrio writes a BigTIFF where GDAL writes a classic TIFF that later
  fails (#1799).
- A COG written from a GeoTIFF or COG that has overviews now copies them, as `gdal_translate -of
  COG` does with its default `OVERVIEWS=AUTO`: the overviews keep the source's sizes, pixels, masks
  and recorded resampling instead of being computed again with the COG's cubic resampling. `terrio
  convert -f COG`, `terrio translate -f COG` (when it changes nothing), Python `terrio.convert` and
  `write_raster`/`Raster.write` of a lazy raster, the MCP tools (through the CLI), the Rust
  `LazyRaster::write` and JavaScript `toBytes` all do it. The `OVERVIEWS` creation option takes
  GDAL's values (`AUTO`, `IGNORE_EXISTING`, `FORCE_USE_EXISTING`, `NONE`; others are an error) and
  `OVERVIEW_COUNT` keeps the first levels of the source's (#1608).
- Cloud Optimized GeoTIFF writes now honor the `STATISTICS` creation option (`AUTO`, `YES`, and
  `NO`) across in-memory, streaming, Python (`terrio.Raster.write`, `terrio.rio.open`,
  `terrio.rio.shutil.copy`, `terrio.convert`), and CLI (`terrio convert -f COG --co STATISTICS=...`)
  surfaces, writing GDAL-formatted `STATISTICS_MINIMUM`, `STATISTICS_MAXIMUM`, `STATISTICS_MEAN`,
  `STATISTICS_STDDEV`, and `STATISTICS_VALID_PERCENT` band items into `GDAL_METADATA`, and both COG
  and GeoTIFF writes now warn on unrecognized creation options (`driver COG/GTiff does not support
  creation option <KEY>`) (#1713).
- Native raster writers warn on creation options they do not recognize instead of ignoring them
  silently, and the optional GDAL backend's vector writer keeps M coordinates and declares M
  dimensions on OGR layers (#1751).
- `terrio::ops::warp` gains `NearestWarpPlan`, a reusable nearest-neighbour warp. It computes once,
  for a source grid and CRS and a destination grid and CRS, the source pixel that `warp` with
  `Resampling::Nearest` samples for each destination pixel. It then applies that mapping to any
  number of single-band planes on the same grids, with no further coordinate transformations.
  Callers that warp hundreds of planes (time steps, ensemble members or bands of a stack) onto the
  same grid pay for the projection once (#1790).
- Adds `terrio vpc build`, which indexes point cloud tiles in a [virtual point
  cloud](https://github.com/PDAL/wrench/blob/main/vpc-spec.md) (`.vpc`) as `pdal_wrench build_vpc`
  does, so PDAL (`readers.stac`) and QGIS can open the tiles as one dataset (#1648).
- Add explicit Shapefile character encoding overrides via the `ENCODING` open option
  (`terrio.open_vector`, `terrio.open_stream`, `terrio convert --oo`, `terrio info --oo`,
  GDAL-backed reads, and JS `openVector`) and the `encoding=` parameter on
  `terrio.pyogrio.read_dataframe` and `terrio.pyogrio.read_info`, recognize `.cpg` files containing
  Windows UTF-8 code page `65001` or a leading UTF-8 BOM, and report `"ISO-8859-1"` in
  `terrio.pyogrio.read_info()["encoding"]` for Shapefiles that terrio does not recode (#1645).
- Support GDAL's `/vsisubfile/OFFSET_LENGTH,PATH` and `/vsisubfile/OFFSET,PATH` virtual paths across
  local files, HTTP(S) URLs, S3/GCS/Azure objects, nested `/vsizip/` archives, and nested
  `/vsisubfile/` slices, reading strictly within `[OFFSET, OFFSET + LENGTH)` without fetching
  outside the byte range; also detect GRIB (including WMO-prefixed bulletins) and JPEG 2000
  signatures in `terrio.rio.MemoryFile` and `terrio.rio.open(io.BytesIO(...))` when no filename or
  extension is supplied (#1650).
- `terrio.rio.shutil.copy` now writes GDAL-compatible VRT files (when `driver="VRT"` or the
  destination ends in `.vrt`) referencing the source dataset without copying its pixels, preserving
  georeferencing, nodata values, tags and custom domains, band descriptions, units, scales, offsets,
  color interpretation, color tables, GCPs/RPCs, and per-dataset masks. Opening a VRT (or any
  read-only driver in `r+` update mode) for pixel writing (`terrio.rio.open(..., "w"/"w+",
  driver="VRT")`, `.vrt` extensions, `DatasetWriter`, `MemoryFile`, or `r+` updates) is now refused
  immediately at open time with `DriverCapabilityError` directing VRT callers to
  `terrio.rio.shutil.copy()` or `terrio.mosaic()`, instead of accepting writes and failing on close
  (#1658).
- `terrio` and `terrio.rio` now support cooperative cancellation of `WarpedVRT` reads,
  `terrio.rio.warp.reproject`, resampled `DatasetReader.read`, and `terrio.warp` through
  `CancelToken` and the `contextvars`-backed `cancel_scope(token=..., timeout=..., deadline=...)`
  context manager, as well as explicit `progress` callbacks on `WarpedVRT`, `WarpedVRT.read`, and
  `terrio.rio.warp.reproject` (#1659).

### Fixes

- terrio's Python layer no longer gives pyproj a CRS definition read from a dataset whose `init`
  names a file: a vector layer's `.prj` or GeoParquet `crs`, exported through the Arrow stream,
  `to_geopandas` or `terrio.pyogrio`, and the CF grid-mapping attributes the xarray accessor reads,
  holding `+init=FILE:KEY` (or the same PROJ parameters as a JSON object), give no CRS (the vector
  exports with their usual warning), and PROJ never opens FILE. `+init=epsg:<code>` keeps its CRS
  (#1642).
- `terrio.check_drivers` and the `driver=` argument of `terrio.rio.open` and `DatasetReader` now
  refuse a dataset that one of terrio's readers would open with a driver the list leaves out,
  whatever its name: an ERDAS Imagine file (by its header), a directory holding a Zarr store or
  array, a data file with an ENVI or EHdr header beside it, and, in a zip archive's member, the same
  data files, an SRTM tile (by its name and size) and a Zarr store. Before, such a dataset named for
  an allowed driver, such as `image.tif`, passed the list and was opened with the other driver
  (#1643).
- An error of terrio's JPEG 2000 or GRIB reader about a remote file no longer repeats the file's URL
  with its query: read lazily (`terrio.rio.open`, `terrio.open_raster(..., lazy=True)`,
  `terrio.info`), a file these readers cannot read is named as terrio's other diagnostics name it,
  without userinfo and with its query and fragment replaced by `<redacted>`, so the credentials of a
  signed URL no longer reach the message, a log or a traceback (#1641).
- Building a virtual point cloud (`terrio vpc build`) on Windows now derives each tile's STAC item
  `id` from its filename stem instead of producing an empty string (#1653).
- terrio's check for a stored CRS definition whose `init` names a file, added in #1642, now also
  covers the forms and places below, so that PROJ never opens such a file. `+init=epsg:<code>` keeps
  its CRS (#1665).
- Mark temporary writer spill files as NTFS sparse files on Windows before sizing them, preventing
  multi-gigabyte sparse GeoTIFF opens from zero-filling disk and timing out (#1668).
- Building the WebAssembly memory64 (`wasm64-unknown-unknown`) target compiles again: the
  `/vsisubfile/` head-probing helpers in `crates/terrio/src/vfs.rs` are gated on `target_family =
  "wasm"` instead of `target_arch = "wasm32"` (#1652, #1666).
- Extracting a zip archive's member now refuses a member whose bytes end before the size its headers
  declare, as it already refused one holding more, and as `terrio.vsi_read` and the `terrio vsi`
  commands refuse it. The driver lists of `terrio.check_drivers` and `driver=` identify an archive's
  member by its declared size (an SRTM tile by its name and size, since #1643), so the copy the
  readers open now holds the size the check read (#1676).
- terrio reads a name written as a URL of a scheme it does not read (`ftp://`, `gcs://`), or with a
  `/vsi` prefix it does not read (`/vsis3_streaming/`), as a local path. The open errors that then
  report it missing or of an unrecognised format named it as given, with the password of its
  userinfo or the signature of its query; they now name it without its userinfo, query and fragment,
  as terrio's other diagnostics name locations. So does the refusal of an `az://` or `/vsiaz/`
  location whose account name is not valid. A local file name is still named as given (#1681).
- `terrio convert` and `terrio translate` now preserve palette color tables on GeoTIFF and COG
  outputs even when the source TIFF stores `ColorMap` (tag 320) alongside a non-palette
  `PhotometricInterpretation` (such as GeoTIFFs written by GDAL/rasterio where `write_colormap` runs
  after pixel writes), and `terrio translate` now preserves internal and `.msk` sidecar dataset
  masks to GeoTIFF and COG across copies, windows, resizing, scaling, and retyping while refusing
  output formats that cannot store dataset masks (#1689).
- Fix runtime panics in `wasm64-unknown-unknown` warp progress and cancellation by gating
  `std::time::Instant` usage in `crates/terrio/src/ops/warp.rs`, `crates/terrio/src/cancel.rs`, and
  `python/src/cancel.rs` on `all(target_family = "wasm", target_os = "unknown")` instead of
  `all(target_arch = "wasm32", target_os = "unknown")` (#1693).
- Fixed `warp`, `reproject`, and `WarpedVRT` to copy source pixels verbatim when warping onto the
  source grid itself or onto a whole-pixel translation in the same CRS, matching GDAL 3.12's
  `GDALTransformIsTranslationOnPixelBoundaries()` fast path. Previously, `cubic_spline` blurred
  whole-pixel aligned grids (reducing a 600 impulse to 266.6667 and altering pixels next to nodata
  holes), `lanczos` introduced floating-point sine rounding noise, and `rms` took absolute values of
  negative source pixels (#1687).
- `terrio.rio.warp.transform` and `terrio.rio.warp.transform_geom` now raise `TransformError("Point
  outside of projection domain")` when any point fails to transform, is outside the target
  projection's domain, or has non-finite coordinates, matching rasterio's failure contract instead
  of silently returning `inf` (#1686).
- `terrio.rio.CRS.to_proj4()` and `to_dict()` now export through terrio's native GDAL 3.13.3 PROJ
  writer (`terrio._terrio.crs_to_proj4_gdal` / `SpatialRef::to_proj4_gdal`), fixing empty exports
  for 164 projected EPSG CRSs (Swiss LV95, Hotine Oblique Mercator variants A/B, Cassini-Soldner,
  south-orientated Transverse Mercator, EASE-Grid 2.0 CEA, Equal Earth, Polyconic, New Zealand Map
  Grid, Belge Lambert 72, hyperbolic Cassini-Soldner, spherical LAEA, and others) and fixing
  grad-to-degree conversion and prime meridian export (`+pm=paris`, etc.) for NTF (Paris) and other
  non-Greenwich CRSs (#1688).
- COG writing inside `terrio::with_thread_limit(n, ..)` (`with terrio.thread_limit(n):` in Python)
  now stays within the limit. Before, the streaming COG writer compressed on the whole thread pool
  whatever the limit, so `thread_limit(1)` on an 8-thread machine used several threads. `LazyRaster`
  gains `read_window_with_threads` and `read_geotiff_samples_with_threads`, which take the limit as
  an argument of one read. And terrio now knows the usable memory (`terrio::usable_memory`) on
  Windows and macOS, so a raster too large for the machine is refused there with a clear error, as
  it already is on Linux (#1698).
- `Raster.read`, `Raster.read_mask`, `Raster._read_level_mask`, `terrio.convert(..., srcwin=...)`,
  and `terrio.xyz(..., srcwin=...)` now raise `terrio.InvalidArgumentError` (a `ValueError`
  subclass) instead of `OverflowError` when given a pixel window or `srcwin` with negative offsets,
  negative dimensions, overflowing integer coordinates, or non-integer values (#1709).
- `terrio.rio.io` now exports `DatasetReaderBase`, `DatasetWriterBase`, `BufferedDatasetWriterBase`,
  and `MemoryFileBase` (including in `__all__`), matching `rasterio.io`'s base-class `isinstance`
  and `issubclass` hierarchy across readers, writers, buffered writers, `MemPointerDataset`,
  `WarpedVRT`, `MemoryFile`, and `ZipMemoryFile` (#1710).
- Fixed `build_emit_quality_mask` (Rust `terrio::hyperspectral::build_emit_quality_mask` and Python
  `terrio.build_emit_quality_mask` / `terrio.hyperspectral.build_emit_quality_mask`) so a set binary
  flag (`1.0`) is no longer canceled when another selected band contains a raw fill value
  (`-9999.0`) or `NaN` (#1711).
- `terrio.proximity(..., distunits="GEO")` and `terrio proximity --distunits GEO` now compute exact
  Euclidean distances in georeferenced units across both axes on non-square and rotated grids,
  instead of scaling pixel distances by pixel width alone. `--maxdist` is likewise evaluated in true
  georeferenced units rather than dividing by `|gt[1]|` (#1712).
- `terrio.rio.CRS` now compares coordinate reference systems semantically via a pure-Rust
  implementation matching GDAL 3.12.1 (`OSRIsSameEx`) and exposes `CRS.equals(other,
  ignore_axis_order=False)`, while custom WKT2 CRSs, including `BOUNDCRS` with `+towgs84` and US
  survey feet projections, preserve projected metadata, linear units, and clean PROJ parameter
  export without spurious datum-omission warnings (#1716).
- Raster calculator expression parsing, compilation, evaluation, name collection, and AST drop now
  stay well within small thread stacks (such as 1 MiB debug stacks on macOS ARM64) instead of
  overflowing on deeply nested expressions or long binary operator chains (#1742).
- `terrio-crs` now prevents late negative grid lookups from hiding grids registered via
  `register_grid`, stops vertical transformations with an error when a required grid fails to
  download (matching PROJ 9.9.0), exposes `crsEquals` in the JavaScript/WebAssembly bindings,
  delegates Python WKT2-to-WKT1 conversion to `terrio-crs` when `pyproj` is absent, adds explicit
  compatibility-mode parity tests, and documents all intentional divergences from GDAL in one
  central table (#1752).
- A JPEG-compressed GeoTIFF read under `terrio.set_max_threads(n)` (Python) or
  `terrio::set_max_threads(n)` (Rust) now decodes its tiles on `n - 1` worker threads beside the
  caller, as it does under `RAYON_NUM_THREADS=n`. Before, such a read decoded every tile on the
  calling thread, so a cap of 4 was as slow as a cap of 1 (#1765).
- A GeoTIFF or COG converted from a Zarr array now has its first band read as `Gray` (the other
  bands `Undefined`), as `gdal_translate` writes it with GDAL 3.13.3; it was `Undefined`. This is
  the colour-interpretation item left over from #1738 in #1278. A Zarr array's own bands still read
  as `Undefined`, as in GDAL (#1761).
- Follows #1681 and #1733, and covers the case #1733 lists under its Limitations. terrio reads
  `?...` and `#...` in an `s3://` or `/vsis3/` name as part of the object's key, and requests the
  object with them percent-encoded (`%3F`, `%23`). The HTTP layer named that request URL as sent, so
  a name such as `s3://bucket/dem.tif?X-Amz-Signature=...` had its signature repeated as
  `.../dem.tif%3FX-Amz-Signature%3D...`, while terrio's other messages show it as
  `s3://bucket/dem.tif?<redacted>`. The HTTP layer now names a URL without what follows a `%3F` or
  `%23` in it, as it already did after a `?`. The errors of a server-side copy and of a batched
  deletion, and the entries of a copy report, name such a key's `s3://` name through
  `vsi::redact_diagnostic_location` (#1756).
- A metadata document read from a remote store (a Zarr store's `zarr.json`, a missing `.zmetadata`)
  is now kept in the process-wide cache even when another object is written, changes or is found
  unreadable while the read is in flight. Before, any of those events anywhere in the process kept
  every document read in flight out of the cache, so the next open requested the same documents
  again (#1767).
- `vector-clip` (`terrio.clip_vector`, `ops::vector_clip::clip`) now cuts a line where it meets
  itself, as `gdal vector clip` (GDAL 3.13.3, GEOS 3.14.1) does: a line that crosses itself, touches
  itself at a vertex or turns back from a vertex on the region's edge comes out as one line per loop
  and tail, in the order along the source, with the mean Z/M at a crossing. The lines of a
  multi-line are cut where they cross one another. Terrio used to keep such a line whole. Clipping
  is also faster on large layers, as features are clipped on terrio's pool (#1770).
- Disables `zlib-rs`'s unused `c-allocator` default feature in workspace `Cargo.toml`
  (`default-features = false, features = ["std"]`), keeping `std` and `rust-allocator` while
  eliminating stray `(import "env" "malloc"/"free")` imports in unoptimized (`--dev`)
  `terrio-js/core` WebAssembly builds (#1789).
- Writer errors name an output location without its userinfo, query and fragment, as terrio's other
  diagnostics name locations: the refusal of an output that is not local (`cannot write to '...':
  only local outputs are supported`), the error for an output whose name does not tell its format (a
  query hides its extension), and the point cloud writers' errors creating their file no longer
  repeat the signature of a signed URL or the password of a URL, through every writer, the `terrio`
  command line and `terrio.rio`. A local name is still named as given. The EPT reader's refusal of a
  dataset in an archive or in a byte range of another file names it the same way, and `terrio.rio`'s
  `driver_from_extension` names the extension of a name as `terrio.rio`'s other messages name
  datasets (#1733).
- A GeoParquet bounding-box read (`bbox=` in Python, `spatial_filter` in the Rust feature reader)
  now keeps the rows whose geometry intersects the box, as GDAL 3.13.3 does. Before, a row was kept
  when its covering bounding box met the box: a Float32 covering (rounded outwards) kept a row whose
  geometry does not meet the box, and a geometry whose bounding box overlaps the box without the
  geometry reaching it was kept too (#1784).
- Follows #1681 and covers what it listed under Limitations. The format readers that word their own
  error about the file they open (JPEG 2000, netCDF, HDF5, Arc/Info grids, SRTM tiles, Zarr stores),
  and the errors of subdataset names that wrap a location (`NETCDF:"gcs://...":var`,
  `HDF5:"ftp://..."://path`, `ZARR:"..."`, `GTIFF_DIR:1:ftp://...`), repeated the password or query
  of a name that terrio reads as a local path but that is written as a location. They now name it as
  the errors #1681 covers do, through `vfs::shown_local_path`. A local file name is still named as
  given (#1730).
- A GeoParquet file written by terrio declares the `TYPE_DEFINED_ORDER` column order for its Float
  and Double columns, as GDAL does. Arrow C++ readers (GDAL, pyarrow dataset filters) now keep the
  min/max statistics of the bounding-box covering columns (`geometry_bbox.xmin/ymin/xmax/ymax`), and
  skip the row groups outside a spatial filter, which they did not do on terrio's files before
  (#1807).
- `terrio translate -f COG` now computes the COG's overviews in the block geometry GDAL 3.13.3 gives
  them: the source's blocks for an output of the source's size whose window starts on a block,
  128-pixel chunks otherwise (resized output, unaligned window). Before, translate always computed
  them in 128-pixel chunks, so a Float64 cubic overview across infinities differed from GDAL in
  4,088 pixels (NaN where GDAL has inf); translate's output is now byte-identical to convert's
  (#1830).
- With `TERRIO_GDAL_COMPAT=3.13`, `terrio translate --ot Float32` of a Float64 raster now stores
  values beyond Float32's range, and infinities, as the largest Float32 value of their sign, as GDAL
  3.13.3's `gdal_translate -ot Float32` does (`GDALCopyWords`). Before, 1e39 and +/-inf were written
  as +/-inf. The default 3.12 profile is unchanged: GDAL 3.12.2 stores infinities there (measured),
  as does terrio. NaN, in-range values and rescaled outputs (`--scale`) are unchanged (#1836).
- WKB and EWKB geometry decoding now emits a warning (`WKB: non-closed ring detected`) when a linear
  or curved polygon ring is not closed, batch GML/WKB functions tag each item's warnings with
  `feature {i}: ` (matching error indexing), `force_to` / `force_to_wkb` refuses converting unclosed
  `CurvePolygon` and `MultiSurface` geometries to `Polygon` or `MultiPolygon` (matching GDAL
  3.13.3), and `Geometry::has_arcs` / `Geometry.has_arcs` / `Geometry.hasArcs` / `is_curved_wkb(...,
  arcs_only=True)` test for actual circular arcs (matching GDAL's `HasCurveGeometry(True)`) (#1842).
- `terrio translate -f COG` of a source that has overviews now writes the overview levels
  `gdal_translate -of COG` gives when the output is resized (`--outsize`, `--tr`) or otherwise not a
  plain copy of the source (a window, a band list, `--ot`, a resampling): one level per source
  overview that is smaller than the output relative to the window read, at that overview's reduction
  of the output's size, read from the source overview by nearest neighbour. Before, the levels were
  halved from the output's size, so their count and sizes differed from GDAL's (`--outsize 50% 50%`
  of a 4096x2048 source with overviews gave 1024x512 and 512x256 where GDAL copies 512x256 only)
  (#1838).
- `terrio mcp` answers a line on standard input that is not valid UTF-8 with a JSON-RPC parse error
  (`-32700`) and goes on serving. Such a line used to end the server, with the commands still
  running (#1853).
- JPEG rasters now populate band color interpretations when opened lazily or eagerly: 1-band JPEGs
  report `Gray`, 3-band JPEGs report `Red`, `Green`, `Blue`, and 4-band CMYK/YCCK JPEGs report
  `Cyan`, `Magenta`, `Yellow`, `Black`. Baseline 4-component Adobe YCCK JPEGs are also converted to
  CMYK via libjpeg's `ycck_cmyk_convert` before assigning CMYK roles, rather than returning raw
  Y/Cb/Cr/K planes. Copying or converting a 3-band JPEG to GeoTIFF, COG, or a JPEG-compressed COG
  now preserves `red, green, blue` instead of `gray, undefined, undefined` or `gray, green, blue`
  (#1633).
- Fixed `terrio.rio` boundless reads of colour-band subsets on alpha-masked rasters (such as reading
  bands `[1, 2, 3]` or `1` from an RGBA GeoTIFF with `boundless=True, masked=True`, or with
  bilinear/cubic resampling) raising `ValueError: 4 is not in list` (#1632).
- `transform_bounds` (in Rust `terrio-crs`, `terrio`, CLI, xarray, and
  `terrio.rio.warp.transform_bounds`) now expands longitude bounds to the full `[-180°, 180°]` range
  (in the target CRS's angular units) when a non-identity transformation into a wrapping geographic
  CRS has an edge crossing the antimeridian or covering a full longitude revolution. Previously,
  sampling only wrapped edge points cut off the gap between ±180° and the adjacent sample (for
  example returning `-163.69°` west bound for a 0.1° global sphere grid with default densification,
  or collapsing to a single longitude at `densify_pts=0`) (#1635).
- Fixed lossy WebP encoding (both standalone `WEBP` files and GeoTIFF tiles with `COMPRESS=WEBP`) so
  that flat colors and flat regions decode uniformly instead of alternating above and below the
  target color in a 16x16 macroblock checkerboard, reducing encoded sizes on flat tiles while
  preserving textured image quality (#1634).
- WKB exports (`Layer.to_wkb()`, the default WKB column of `Layer.to_arrow()`, `terrio.open_stream`
  Arrow and layer exports, `Layer.to_geopandas()`, JavaScript `Dataset.toArrowIPC()`, and
  `terrio::vector::to_wkb()`) now preserve M and ZM coordinates using little-endian ISO WKB type
  codes (`2001` to `2007` and `3001` to `3007`), and `Layer.geometry_type` and `terrio.info()` now
  report `" M"` and `" ZM"` suffixes for measured layers (#1636).
- `terrio.rio.open` now preserves real `Affine(1, 0, 0, 0, -1, height)` geotransforms across all
  raster formats (such as GRIB2, Esri ASCII, worldfile-backed images, GeoJP2, EHdr, ENVI, ERS, RST,
  NetCDF, Zarr, and VRT) instead of replacing them with `Affine.identity()` and marking the dataset
  unreferenced. `Raster.has_transform` now returns `bool` (previously `bool | None`) across every
  format via `LazyRaster::has_geo_transform()`, and drivers whose formats can lack a geotransform
  (EHdr, ENVI, ERS, RST, NetCDF, HDF5 including geolocation-only swaths, and Zarr) explicitly record
  `geotransform_present`, so converting unreferenced datasets in those formats to GeoTIFF, COG, PNG,
  JPEG, WebP, or JP2 preserves their unreferenced status as GDAL does (#1638).
- Shapefile MultiPatch records (shape type 31) are now decoded as 3D `MultiPolygon` geometries with
  Z (and optional M when present and above `-1e38`) across eager, ranged, streamed, spatially
  filtered, remote and archive reads, instead of returning null geometries and a `"None"` layer
  geometry type (#1660).
- GeoTIFFs written with a user-defined CRS (without an EPSG code) now include `GeogCitationGeoKey`
  with the geographic CRS, datum, prime meridian, and (when user-defined) ellipsoid names, and write
  `GeogEllipsoidGeoKey` 7019 for GRS 1980 and 7030 for WGS 84 from both PROJ strings and WKT across
  `terrio.Raster.write` and `terrio.rio.open`, so GDAL/rasterio and terrio read the written file
  back as equal to the CRS it was written with (#1714).
- `network_stats()` (and the Rust API's `fetch_stats`, by host and by file) counts every request
  that may have reached the server. Two kinds were missing. The first is a request a parallel read
  abandons when it stops, for example after another range fails. The second is a response whose body
  failed or was cut short part way. An abandoned or unanswered request now counts with no bytes
  received, and a cut-short response counts with the bytes it delivered. A request that could not
  resolve its host, connect (refused or unreachable) or set up TLS, or that was refused before
  sending, such as an invalid URL, is still not counted (#1719).
- In Pyodide, `terrio.rio.shutil.copy` to a `.vrt` path raises an error saying that VRT files are
  not supported in WebAssembly, since terrio reads no VRT files there. The Pyodide wheel and the
  aarch64 Linux wheels build again (#1874).

### CRS engine (terrio-crs 0.4.0)

- `terrio-crs` 0.4.0 compares CRSs semantically, as GDAL 3.12.1's `OSRIsSameEx` does (exposed as
  `terrio.rio.CRS.equals` and as `crsEquals` in the WebAssembly bindings); reads a CRS in
  WebAssembly from 128 KiB chunks of the EPSG table instead of the whole table, and no longer
  indexes the table on the first native lookup of a stored EPSG code; expands geographic
  `transform_bounds` across antimeridian crossings; keeps late negative grid lookups from hiding
  grids registered with `register_grid` and stops a vertical transformation whose required grid
  fails to download, as PROJ 9.9.0 does; and writes `GeogCitationGeoKey` and ellipsoid codes for
  user-defined CRSs in GeoTIFFs (#1628, #1635, #1714, #1716, #1752, #1768).

### Performance

- Concurrent multi-threaded windowed reads through mosaic and warped VRTs over striped GeoTIFFs now
  avoid thread-pool oversubscription by coordinating Rayon and GeoTIFF decode worker budgets across
  concurrent outside callers, bypass `f64` staging on 1:1 `SimpleSource` VRT pass-through reads and
  same-type lazy warps, and cache aligned `VRTWarpedDataset` blocks in a bounded per-reader LRU so
  adjacent tiles reuse warped blocks instead of re-decoding full-width strips (#1607).
- Replace `jpeg-encoder` in production JPEG encoding paths with a pure-Rust baseline 8-bit JPEG
  encoder in `crates/terrio/src/jpeg/` with runtime-dispatched AVX2, SSE2, and NEON kernels that
  produce byte-for-byte identical output to the scalar path on every CPU. Encoded JPEG bytes now
  match libjpeg-turbo's integer FDCT, color conversion, and Annex K quantization/Huffman pipeline
  (so output bytes differ from `jpeg-encoder` 0.7.1 while improving throughput and slightly reducing
  file size) (#1657).
- GeoTIFF and COG writes with a predictor are faster: the horizontal (`PREDICTOR=2`) and
  floating-point (`PREDICTOR=3`) predictors difference each row forward from a copy instead of in
  place from its last sample, so the loops vectorize. Output is byte-identical. On four threads
  without overviews, a ZSTD write with predictor 2 takes 23% less time, and with predictor 3 22%
  less (#1691).
- Windows of a local sharded Zarr array read faster on several threads: the inner chunks of a shard
  that one read fetches together are now decoded in parallel on the thread pool, where they were
  decoded one after another. A 512 x 512 window inside one shard takes 0.69–0.75x main's time in the
  perf matrix and now reads at 0.88–0.96x GDAL's time, where it took 1.26–1.38x. Values, bytes read
  and requests are unchanged; remote stores are unaffected (#1694).
- Remote GeoParquet reads (`terrio.open_stream`, `terrio.open_vector`, `terrio.sql`,
  `terrio.pyogrio.read_arrow`, `terrio sql` on a URL) transfer fewer bytes when the columns they
  read leave gaps between row groups, as a file's `bbox` covering column does. The parallel pieces
  of a prefetch are now cut at those gaps rather than at equal lengths, and the gap blocks are not
  requested; requests and rounds do not change. On the 101 MB `buildings_est` file over HTTP, the
  `area_in_meters < 5.2` read drops from 99.2 MB to 91.3 MB and a whole read from 99.4 MB to 91.1
  MB: 5–7% faster at 50 Mbit/s. Rows are unchanged (#1695).
- `terrio.open_stream` of a FlatGeobuf URL without a bbox now downloads the file without its spatial
  index to a temporary file and reads it a batch of features at a time, as `terrio convert` has done
  since #1538. Before, it read the whole layer into memory, index included. Over HTTP, a
  400,000-polygon file transfers 130,806 KiB instead of 147,459 and peaks at 335 MB instead of 654
  (GDAL: 130,819 KiB, 312 MB). Values are identical (#1723).
- `terrio info` and `terrio.info` (without layers or open options) summarize a shapefile, local or
  at a URL, from the headers of its files, as GDAL's `ogrinfo -so` does: a remote shapefile takes
  one round of 5 requests and 25 KB where it downloaded its whole `.shp`, `.shx` and `.dbf`, and a
  local one no longer reads its features. The feature count is now the `.shx`'s and the extent the
  `.shp` header's, as GDAL 3.13.3 reports them, so records marked deleted in the `.dbf` are counted
  and inside the extent; `info -l`/`--oo` and a read of the layer still leave them out (#1724).
- The raster calculator (`terrio calc`, `terrio::ops::calc`, and the bindings over it) evaluates
  expressions 2 to 24 times faster on real imagery and DEMs than the typed interpreter of #1685,
  with the same output bit for bit (a NaN made by arithmetic on NaNs may differ in sign or payload,
  which Rust leaves unspecified). Evaluating an NDVI of two 10980 x 10980 Sentinel-2 bands goes from
  2.1 s to 0.18 s, and classifying a 20012 x 20012 DEM by three thresholds from 3.6 s to 0.53 s, on
  an 8-core desktop CPU. The whole `terrio calc` commands, files read and written, go from 3.4 s to
  1.4 s and from 6.1 s to 2.6 s. It also fixes a panic when `where()` chose between booleans rounded
  with negative decimals, e.g. `where(A > 0, round(A > 0, -1), True)` (#1720).
- Streamed GeoPackage writes read their input once: `terrio convert` to GeoPackage, and the Rust
  `FeatureWriter` without a profile, no longer read a layer with a geometry type or a CRS a first
  time to profile it. Converting a 151 MB FlatGeobuf of 400,000 polygons reads 135 MB instead of 270
  MB, the same as `ogr2ogr` (134 MB), and takes 0.43 s instead of 0.71 s. The output is unchanged
  except for its timestamp (#1737).
- `terrio convert` and `terrio.convert` now copy a Zarr store to a GeoTIFF or COG a strip of rows at
  a time instead of reading the whole array. Strips are aligned to the chunks the store reads, which
  for a sharded store are the inner chunks. The 1.7 GB 32768² UInt16 `zarr-large` stores now convert
  in 0.3 GB of memory instead of 3.9 GB, and they now succeed under a 512 MiB memory cap, where they
  used to fail. A Zarr store without georeferencing now spans (0, 0) to (width, height), as an
  ungeoreferenced GeoTIFF does, both when read whole (`open_raster`, Python, clip, warp) and when
  read by window. Before, it spanned (0, height) to (width, 2 × height). `terrio.convert` now writes
  no geotransform for any source without one, as the CLI already did and as GDAL 3.13.3's
  `gdal_translate` does. Before, a Zarr store got `(0, 1, 0, 2 × height, 0, -1)`, and a `srcwin` of
  an ungeoreferenced GeoTIFF or PNG got one placing the window's corner, such as `(5, 1, 0, 60, 0,
  -1)`. Contour and translate also read Zarr stores a strip of rows at a time now, with the same
  output as before (#1738).
- A remote GeoParquet read over a high-latency link no longer splits its read-ahead runs into up to
  8 parallel pieces. While the file's shortest response time is 150 ms or more, each run is fetched
  in one request, together with the bytes between its column chunks. Separate runs are still
  requested together. On faster links, and whenever `TERRIO_HTTP_MULTIRANGE` or
  `GDAL_HTTP_MULTIRANGE` is set to `PARALLEL`, `SERIAL` or `SINGLE_GET`, reads behave as before.
  Against AWS S3 from Europe (shortest response 191 ms), a whole read of `buildings_est` (98 MB)
  sends 9 requests instead of 39 and takes 10.5 s instead of 12.7 s (median) (#1727).
- On x86-64 CPUs with AVX2, JPEG decoding uses SIMD kernels for the 8x8 inverse DCT, fancy 2x1 and
  2x2 chroma upsampling and YCbCr to RGB conversion. A one-thread whole read of a 4096 x 4096 RGB
  JPEG-in-TIFF goes from 109 ms to 61 ms. Decoded samples do not change (#1741).
- A shapefile at a URL or in S3 read without a bbox, or with one but without a usable `.qix`, is no
  longer downloaded to a temporary directory: after the first bytes of its files, the rest of its
  `.shp` and `.dbf` is requested once each, the two at once, and decoded as it arrives, as GDAL
  reads one through `/vsicurl/`. `terrio.open_stream` of such a URL without a bbox now reads in
  bounded memory (about 3.5 MiB of each file besides its batches) instead of holding the whole
  layer, the `.shx` is no longer fetched beyond its first bytes, and a `.dbf` response cut short
  fails the read instead of giving the features without their attributes (#1740).
- GeoTIFF reads of LZW-compressed strips and tiles decode 1.2x to 1.3x faster on a single thread,
  Float32 with the floating-point predictor included: the one-thread read of the perf-matrix
  `f32_lzw_p3` raster goes from 1.04-1.09x GDAL's time to 0.82-0.84x, and 16 windows from 1.21x to
  0.99x. Output is unchanged (#1748).
- Writing a GeoPackage from layers in memory (`terrio.write_vector`, `terrio::write_vector`) peaks
  at about the size of the source layer plus a few tens of MB instead of two to three times that,
  and `terrio.write_vector` of a `Layer` or of a one-layer `VectorDataset` no longer copies the
  layer before writing it. The tables and rows written are unchanged (#1754).
- A GeoPackage tile pyramid at an HTTP(S) or S3 URL is now read by window and overview through range
  requests instead of being downloaded whole: `terrio.open_raster_lazy`, `rio.open`, `terrio
  translate --srcwin`/`--outsize` and `terrio info` fetch the header, the tables that describe the
  raster, the index pages and the covering tiles, about 0.1 MB for a window of a 48 MB PNG-tile
  pyramid (was 48 MB, and 96 MB for `info`). A read decimated by 8 now comes from an overview and
  equals GDAL's, where the whole highest level was downloaded and decimated (values differed by up
  to 57). `terrio info` of a raster-only GeoPackage, local or remote, opens lazily and lists the
  zoom levels as overviews, as `gdalinfo` does. Part of #1278 (GeoPackage tiles: "remote files
  downloaded whole, `info` eager") (#1746).
- Writing LZW GeoTIFFs and COGs is faster, with the same bytes written. The encoder itself runs 1.1
  to 2 times as fast on tiles of real DEMs, Sentinel-2 and NAIP imagery. Writing a whole 10240 x
  10240 Float32 DEM with LZW and `PREDICTOR=3` goes from 4.1 s to 2.3 s on one thread and from 1.21
  s to 0.90 s on eight. `PREDICTOR=3` files of the other codecs gain a few percent from the faster
  predictor (#1743).
- JPEG decoding of the whole-image reader, which GeoTIFF JPEG tiles, GeoPackage JPEG tiles and
  baseline JPEG files use, is faster: Huffman decoding refills its bit buffer eight bytes at a time
  and decodes a code together with its extra bits in one table lookup. A one-thread whole read of a
  4096 x 4096 RGB JPEG-in-TIFF goes from about 78 ms to about 56 ms, and dense-coefficient files
  decode up to 2.3x faster. Decoded samples do not change (#1763).
- The first read in a process of a FlatGeobuf, GeoPackage or GeoTIFF whose CRS is stored as an EPSG
  code is 2 to 3.5 ms faster: it no longer indexes the whole 7.7 MB EPSG table (about 2.5 ms) nor
  imports `terrio._crs` and `json` for the Arrow export (about 1.4 ms). Values, CRS and metadata are
  unchanged, and later reads are unchanged (#1768).
- A remote GeoParquet bbox read of a file with an offset index now fetches the data pages that hold
  its rows (and the dictionary page) instead of the whole column chunks of every row group it
  touches, as the local read reads them, and returns the memory of each decoded row group and window
  to the system as it finishes. The 16 bboxes of the 1.9 GB `geoparquet-large` read 262 MB over HTTP
  instead of 490 MB (local: 304 MB) and now complete under a 256 MiB cap through one handle or one
  thread, where they were killed (#1760).
- Reading `multipolygons`, `multilinestrings` or `other_relations` of a sorted OpenStreetMap PBF
  file through `open_stream` no longer holds the whole layer before handing out its first feature: a
  thread reads the file and passes each chunk of relations as it is built, so Luxembourg's
  `multipolygons` peaks at 470 MB instead of 882 MB (GDAL 3.13.3: 556 MB) and delivers its first
  batch after 0.4 s. The candidate areas that wait for the relations are spilled as delta varints,
  so the spill is 43 MB instead of 95 MB and the read takes 89 MB of reads instead of 141 MB. The
  features are identical to those of the whole read (#1764).
- Reading a local Zarr array with a dataset per thread (several `terrio.open_raster` handles of one
  array, or several opens of one Zarr store) now decodes each chunk once between them: the arrays
  open at once with the same metadata document at the same place in a local directory share the
  decoded chunks they keep and the share of the block cache one array may keep. Windows read by 4
  threads over a 12-band cube in one-band chunks read 109 MB instead of 257 MB (need 87 MB), at a
  lower peak memory (#1759).
- The first pass of a CSV read (field types, geometry columns, CRS) now scans batches of records on
  the thread pool (bounded to 64 MiB per batch) and merges the shares in order, and records are cut
  by copying runs between separators instead of byte by byte, reading CSV files 1.5-2.3x faster.
  Types, CRS, quote-separator handling, and values are unchanged (#1749).
- `terrio calc` (and `terrio::ops::calc`, `terrio.calc`) writes integer results to a narrower or
  differently signed integer output type (`type="Byte"` of an `Int16` raster, `UInt16` of `Int32`,
  ...) 4 to 8 times faster, with the same output bit for bit. On 8192 x 8192 rasters and one thread,
  `A` of an `Int16` raster to `Byte` goes from 0.457 s to 0.061 s, and `A + B` of two `UInt16`
  rasters to `Byte` from 0.294 s to 0.100 s (#1773).
- `terrio.open_vector` (and `terrio::open_vector`) of a FlatGeobuf URL without a bbox downloads the
  file without its spatial index, as `open_stream` and `convert` do, instead of downloading it
  whole: 28% fewer bytes for a 2,000,000-point file, 12% fewer for 400,000 lines, which is what GDAL
  reads. The layers are identical (#1781).
- `fill_nodata` (`terrio fill-nodata`, Python's `fill_nodata`) now uses all of terrio's threads,
  with the same output bit for bit. On a 4097 x 4097 LiDAR DTM with 456 interior voids, the whole
  command takes 0.38 s instead of 1.09 s on eight threads, and 1.53 s instead of 7.52 s with nearest
  interpolation and no distance limit. On one thread it takes about the time it did (within 5%)
  (#1785).
- A whole read of a small Zarr v3 shard over HTTP is one round faster: a read covering every inner
  chunk of a shard now asks for the first MiB of the shard at the same time as its index, so a shard
  under 1 MiB (a small overview of a GeoZarr pyramid, a preview) is fetched in one round instead of
  two. Values, nodata, dtype and georeferencing are unchanged (#1787).
- `terrio.open_stream` of a remote FlatGeobuf whose Arrow schema depends on the values (date fields,
  or a geometry encoding other than WKB) now downloads the file once instead of twice: the pass that
  chooses the schema and the stream read the same temporary copy. The record batches are unchanged
  (#1792).
- A whole read of a chunked Zarr array through the Rust API is up to 1.4x faster at one thread: a
  thread now reuses the buffers of the chunks it reads and decodes instead of allocating a file
  buffer and a decoded buffer for each chunk. On local Zarr arrays with Zstandard, Blosc/Zstandard
  or uncompressed chunks, a one-thread whole read of a 64 MB array drops from 75 to 55 ms (GDAL
  3.13.3: 53 ms) and from 22,700 to about 770 minor page faults (1,294 against 23,261 for the whole
  process); values, nodata and metadata are unchanged (#1788).
- Opening a remote Zarr store whose georeferencing comes from X and Y coordinate arrays (the EOPF v2
  GeoZarr layout) fetches the two coordinate chunks in the same round instead of one after the
  other, and keeps them in the process-wide cache of remote files, so reopening the store in the
  same process requests neither: the open takes 2 round trips instead of 3, and a reopen none
  instead of 2. Raster values, georeferencing and metadata are unchanged (#1786).
- A remote FlatGeobuf at a URL whose file name has no extension (an object key, or a signed URL
  without `.fgb`) is now read as one named `.fgb`: `open_vector`, `open_stream` and `convert` stream
  it without its spatial index, and a bbox read uses the index by range requests. Before, such a URL
  was downloaded whole and then refused by `open_vector` and `open_stream` ("format not
  recognized"), and refused by `convert` after its first 16 KiB. A URL named `.fgb` followed by a
  query string already behaved like a plain `.fgb` URL and still does (#1795).
- Reads of a remote Zarr store (and other objects fetched through the same object fetcher) by
  several threads no longer request the same chunk, or the same shard range, more than once when
  they ask for it at the same moment: the later readers wait for the first request and take its
  bytes. Fewer requests and bytes when threads read windows that share chunks; the output is
  unchanged (#1793).
- `terrio convert --spat` and `terrio.convert(..., spat=...)` of a remote FlatGeobuf file with a
  spatial index now read the index nodes on the way and only the features found, by range requests,
  when the filter covers a small part of the file, as a bbox read (`open_vector`, `open_stream`)
  already does. Before, the whole file was downloaded and filtered locally (127.55 MB for 1,626
  features; now 2.03 MB). Files without an index, wide filters, and conversions with a feature range
  or a filter in another CRS keep the streamed copy, so their requests, bytes and memory do not
  change (#1801).
- `convert` and `translate` to a DEFLATE GeoTIFF compress a strip on every thread: a 32768 x 32768
  UInt16 raster copied to a tiled DEFLATE GeoTIFF takes 3.2 s instead of 13 s (GDAL 3.13.3: 2.3 s),
  and to GDAL's default strips of one row 1.5 s instead of 6.5 s (GDAL: 1.4 s), on 32 threads. The
  files are byte-identical to the ones main writes (#1797).
- The covering bbox columns (`geometry_bbox.xmin/ymin/xmax/ymax`) of a GeoParquet file written by
  terrio are now Float32, as GDAL's Parquet driver writes them, instead of Float64. The uncompressed
  file of 400,000 polygons is 5% smaller (127.06 to 120.71 MB, GDAL 120.75 MB). Each box is rounded
  outward (minimums down, maximums up, to the closest float32 that contains the value), so it still
  contains its geometry and the row group statistics of the covering columns cannot prune a row
  group that holds a matching feature. Part of #1274 (GeoParquet item): float32 covering bbox
  columns (#1805).
- Copying a COG that has overviews to a COG (`terrio convert`, `terrio.convert`,
  `LazyRaster::write`) now completes under a small memory limit: the 2 GiB 32768×32768 UInt16 COG
  with its overviews is copied under a 128 MiB cgroup limit (main: refused up to 384 MiB; at 448 MiB
  it completed in 2 runs of 3 and was OOM-killed in the third), at 110–130 MiB of anonymous memory,
  with a file byte-identical to main's. Without a memory limit nothing changes (#1798).
- Reading a whole Zarr cube whose chunks hold one band each (for example 12 bands chunked `[1, 512,
  512]`) now decodes every band straight into its part of one buffer of the window's size, as a cube
  stored in one chunk already was. Before, each band was read into a buffer of its own and copied
  into the window, so the read held the window twice: peak memory is about halved and the page
  faults of the copy are gone. The values returned do not change (#1810).
- `terrio calc` (and `terrio::ops::calc`, `terrio.calc`) evaluates `abs`, unary minus, `~` and
  `sign` of integer rasters, and writes comparison results, 2 to 2.7 times faster on one thread,
  with the same output bit for bit. `abs(A) > 1000` of an `Int16` raster of 8192 x 8192 goes from
  0.133 s to 0.050 s, from 1.12 times `gdal_calc.py`'s time to 0.48 (#1811).
- `terrio.open_stream` of a remote FlatGeobuf file given a `bbox`, whose Arrow schema depends on the
  values (a date field), now profiles the layer it already read through the index instead of reading
  it again. Its features are fetched once whatever the block cache holds: before, a bbox that found
  more features than the 64 MiB block cache holds fetched them twice, with the memory of both
  copies. A stream with `columns` or a feature range wraps its reader and still profiles through a
  second read, as before. The record batches are identical (#1812).
- `terrio translate -f COG` of a large raster now completes under a memory limit instead of being
  killed by the kernel: copying the 2 GiB 32768 x 32768 UInt16 COG (with its overviews) takes 170
  MiB at a 256 MiB cgroup limit and 142 MiB at 128 MiB, and writes the same file as without the
  limit. Without a limit nothing changes (#1813).
- A remote FlatGeobuf read (`terrio.open_stream`, `terrio.open_vector`, a conversion with a reader
  filter) given a bbox that contains the extent in the file's header no longer reads the spatial
  index: every feature is inside the rectangle, so the file is downloaded without its index, as a
  read without a bbox is, and each feature is still checked against the bbox (a feature without a
  geometry is dropped, as before). On a 216.5 MB file of 1.4 M points a stream fetches 149.6 MiB in
  2 requests instead of 413 MiB in 106. GDAL skips the index in the same case (#1814).
- Whole reads of shuffled Blosc Zarr chunks (v2 and v3, byte or bit shuffle, the element as the
  Blosc type) are faster, and the read holds less memory: each Blosc block is unshuffled straight
  into the rows of the output it belongs to, instead of into a buffer of the whole chunk that is
  then copied there. One thread: user CPU time falls 10-24%, and the read takes 5-8% less wall time
  at the quietest runs and 11-21% less at the median under load. Default threads: peak RSS 167 MB to
  134 MB and 23,000 to 14,000 page faults on a 64 MiB Float32 array, GDAL 234-274 MB and
  33,000-44,000. The values are unchanged (#1817).
- In a process under a memory limit of less than 1 GiB (a cgroup's), the remote files that are open
  together now share an eighth of the memory the process can use for their block caches, and the
  process-wide cache has a quarter of that again: a file open alone keeps the whole budget, files
  open together each cache less as they are more. Remote GeoParquet bbox reads from 2, 4 and 8
  threads, each with a file of its own, now complete under 256 MiB with the rows of an unlimited
  read; they were killed. Without a limit (no cgroup, or 1 GiB and up) the caches, requests and
  bytes are as before (#1819).
- `terrio mosaic -f COG` (and the other operations that write a COG in strips: warp, dem, enhance,
  neighbors, pansharpen, create) now takes the same measures `terrio translate` and `terrio convert`
  take under a memory limit: a COG whose mosaic main killed at 256, 384, 512 and 768 MiB completes
  in 204 MiB at a 256 MiB limit, byte-identical to the file written without a limit. Without a limit
  nothing changes (#1820).
- `terrio convert` of a large GeoTIFF to a COG whose overviews are computed (the source has none) no
  longer needs more than 1 GiB of usable memory. Under a memory limit the overview block rows now
  shrink in height from the source's block size until a block row takes at most a quarter of the
  usable memory (the chunks' width stays what the source's block gives), so the 32768 x 32768 UInt16
  `geotiff-large` raster completes at 360 MiB with a peak RSS of 254 MiB, where main refuses it at 1
  GiB. The file is byte-identical to the one written without a limit; without a limit nothing
  changes (#1821).
- A remote FlatGeobuf read as a stream (`terrio.open_stream`, `terrio.convert` and `terrio convert`,
  and the Rust `open_layers`/`convert`) no longer downloads the file to a temporary file before its
  first batch: its features are read in place, in the one request for them (after the header; the
  index is never requested), and the first batch is decoded as they arrive. On the matrix's
  400,000-line FlatGeobuf over a 25 MB/s link the first batch came after 5.3 s and 121.6 MiB, now
  after 1.2 s and 25 MiB (GDAL: 1.6 s, 20 MiB); the batches and the converted files are
  byte-identical to main's (#1826).
- Mosaicking large same-CRS rasters that need resampling to a file no longer holds every source in
  memory. On a 1.6 GB source mosaicked with a 3 m tile, peak memory falls from 2.4 GB to 0.7 GB with
  `nearest` and from 3.9 GB to 1.4 GB with `average`, 2.5 to 3.2 times less. Wall time is the same
  or up to 1.7 times shorter. The output samples are identical to the current whole-raster path.
  Peak memory used to grow with the inputs and now depends mainly on the strip size, so mosaics that
  ran out of memory before can now complete (#1818).
- Converting or translating a GeoTIFF stored in strips of 1024 rows across a 32768-pixel width (one
  64 MB DEFLATE block per strip) to a GeoTIFF is up to 1.5x faster: such a strip is now made of two
  source blocks, decoded on two threads at once, instead of one block decoded on a single thread
  while the rest of the pool waited. Output files are byte-identical (#1825).
- `terrio convert` and `terrio translate -f COG` of a large raster to a COG with computed overviews
  are now admitted under a memory limit from 304 MiB, where main needed 368 MiB (the 32768 x 32768
  UInt16 `geotiff-large` raster: 11-13 s from 304 MiB to 368 MiB, the same bytes as main). The
  memory limits below 304 MiB are still refused cleanly: the write is OOM-killed under 264 MiB
  (measured with the check bypassed), so 256 MiB, 192 MiB and 160 MiB cannot be admitted (#1834).
- `terrio.open_vector` (and the Rust `open_vector`) of a remote FlatGeobuf without a bbox, or with a
  bbox that contains the file's extent, now decodes the layer from the features as they arrive, as
  `open_stream` does, in the same two requests and bytes. The file is no longer downloaded to a
  temporary copy and read whole into memory beside the decoded layer, so the peak is lower (400,000
  lines 576 -> 479 MB, 2,000,000 points 871 -> 613 MB); the layer is identical (#1833).
- A window read of a netCDF variable or an HDF5 dataset (`terrio.rio.open`, `LazyRaster::open`) now
  decodes only the chunks it covers, or the rows of a contiguous variable, instead of decoding the
  whole variable when the file is opened: one 512 x 512 window of a netCDF-4 variable is 5-30x
  faster than before and no longer slower than GDAL's netCDF driver, and four threads reading
  windows peak at about a quarter of the memory (#1757).
- Reading a CRS in a WebAssembly module no longer decompresses and indexes the whole 7.7 MB EPSG
  table: the table is held in 128 KiB chunks that compress on their own, with an index, and a lookup
  of a CRS decompresses the few chunks it needs. Opening a GeoTIFF with an EPSG-coded CRS in the
  full `terrio-js` module (`openUrl`) goes from 22 ms to 7.6 ms once the module is loaded, and from
  40 MB to under 1 MB of memory; a fresh Node.js process that loads the module, opens a COG and
  reads a window takes 12 to 16 ms less (112 to 96 ms, 112 to 101 ms) and peaks at 124 MB instead of
  150 MB. The `.wasm` of the full, core and `terrio-crs` modules is 0.45 MB larger (the table
  compresses less well in chunks); module load and native builds are unchanged. The first CRS lookup
  is 7 ms, not the 2.5 ms of `terrio-js/cog`, which never builds the CRS: the table's share is gone
  (1.2 ms with V8's lazy compilation off), and what is left is V8 compiling, on first call, the CRS
  code an open runs (#1628).
- `terrio.open_stream(url)`, `terrio.convert(url, ...)` and `terrio convert URL ...` now read a
  GeoJSON, GeoJSON text sequence or CSV file at an HTTP(S) URL or in S3 as a stream: the file is
  downloaded once to a temporary file, as before, and read from it a batch of features at a time,
  instead of being held and parsed whole. A 70 MB GeoJSON of 100,000 polygons peaks at 250 MB (1,994
  MB before; GDAL 255 MB) and reads 3.8x faster; a conversion of it to GeoPackage, CSV or GeoJSON
  text sequence peaks at 110-350 MB (1.9-2.6 GB before). Independently of the network,
  `terrio.open_vector` of a local GeoJSON FeatureCollection peaks at 310-330 MB instead of 1.0-1.45
  GB, with identical values (#1629).
- `terrio.rio.vrt.WarpedVRT` now reads and warps only the requested source bands when reading a band
  subset of an independent-band raster, caches warped blocks per band under a strict byte ceiling,
  and bounds working memory with `warp_mem_limit` via band batching and spatial subdivision (#1639).
- PNG output from the PNG driver, MBTiles/PMTiles raster tiles, GeoPackage tiles, raster tile
  folders, and `render::Image::to_png` now selects row filters in libpng 1.6 order (None, Sub, Up,
  Average, Paeth, with strict `<` tie-breaking, zero-cost early exit, and None for indexed palette
  PNGs) and compresses filtered scanlines with terrio's pure-Rust
  `deflate_compress::zlib_compress_rows`, cutting PNG IDAT sizes substantially on empty, sparse,
  smooth, ramp (at ZLEVEL 1 and 6), and `ZLEVEL=1` tiles while keeping encode time fast and pixel
  output identical (#1640).
- A shapefile at an HTTP(S) URL or in S3 that has an `.shx` and a `.qix` is now read with a bbox by
  range requests, as GDAL reads it through `/vsicurl/`: `terrio.open_vector(url, bbox=...)`,
  `terrio.open_stream(url, bbox=...)`, `terrio.convert(url, dst, spat=...)` and `terrio convert URL
  DST --spat ...` fetch the `.qix` nodes the box intersects, the `.shx` entries and `.shp` records
  of the shapes they list, and the `.dbf` rows of the shapes in the box, instead of downloading
  every file. On a 400,000-polygon shapefile, a box of 1% of the extent transfers 16 MiB instead of
  166 MiB (GDAL: 21.5 MiB), with values identical to GDAL's. `terrio.list_layers(url)` of a remote
  shapefile requests the `.shp`'s first bytes only. Reads without a bbox, and shapefiles without a
  usable `.shx` or `.qix`, download the files as before (#1609).
- `terrio.rio.warp.reproject` on band and dataset sources now honours `warp_mem_limit` (defaulting
  to 64 MB when 0, matching `WarpedVRT` and GDAL), subdividing destination regions and warping each
  part from its own bounded source window instead of reading the entire source window into a NumPy
  array up front. Combined with `WarpedVRT`'s spatial region splitting (from #1639), reduced
  reprojected reads of large rasters without overviews stay in bounded memory across `terrio.warp`,
  `WarpedVRT`, and `reproject` while producing identical pixels under default grid-invariant
  sampling (#1647).
- Closing a sparse GeoTIFF written through `terrio.rio` (`sparse_ok=True`) now scales with the
  blocks actually written plus the tile/strip index, rather than the dataset's declared size.
  Unwritten block rows and unwritten tiles within partially written block rows are left at offset
  and byte count 0 in O(1) without allocating or scanning fill samples, both above
  `TERRIO_RIO_IN_MEMORY_LIMIT` and for `sparse_ok=True` datasets above 1 MiB below that limit
  (#1646).
- A SQL query with a `WHERE` clause on a remote GeoParquet file (`terrio.sql`, `terrio sql`,
  `open_stream` and conversions with a `where`) now chooses the rows of the row groups as the reader
  reaches them, rather than reading the filter columns of every row group first: once every row
  group of a choice has rows to read, the next row groups' filter columns are fetched together with
  their other columns. On `buildings_est` (100.8 MB, 148 row groups) a `where` that no row group's
  statistics exclude sends 77–99 requests instead of 296, and takes 3.4–3.5 s instead of 7.5–8.6 s
  behind 170 ms of latency. Rows, values and feature ids are unchanged (#1663).
- VRT reads of plain mosaics are faster: when every source of the requested bands is a
  `SimpleSource` of the band's own type that copies pixels one for one (no kernel, mask, scaling or
  table), full-resolution windows copy the stored pixels instead of placing each through `f64`, and
  a source window that several bands need is read once for all of them. Values are unchanged. A
  window that one source covers whole keeps the zero-copy read added in #1607, which is tried first
  (#1662).
- Lazy GRIB reads keep a decoded band in the block cache as Float32 when each value of the rows they
  keep is one, which takes half the memory. Most GRIB2 fields qualify, because their values are
  unpacked to Float32. Other bands (unit-converted temperatures, for example) stay Float64 as
  before. Three 2048 x 2048 bands read together now fit the default 64 MiB cache whole: reading them
  as sixteen 512 x 512 windows decodes each band once, where it was decoded 9 times. Values are
  unchanged bit for bit (#1664).
- A remote Zarr store opened again in the same process requests only its chunks: its metadata
  documents (`zarr.json`, `.zmetadata`, `.zarray`, `.zattrs`, `.zgroup`), and those it found
  missing, are kept in the process-wide cache of remote files until `clear_http_cache()` runs, as
  GDAL's `/vsicurl/` keeps the properties of the files it read. An object written or deleted through
  terrio is dropped from that cache (#1661).
- A streamed read of a remote GeoPackage table (`terrio.open_stream(url)` and streamed conversions
  of a GeoPackage URL) takes fewer request rounds. Over a 20 ms link, a full read of the 125–138 MB
  matrix fixtures takes 0.62–0.78 times main's time, with the same requests, bytes and rows (#1670).
- A whole read of a remote GeoParquet file (`terrio.open_stream`, `terrio.pyogrio.read_arrow`,
  `arrow::open_geoparquet`) takes fewer request rounds. Each window of row groups still announces
  the row groups after it, twice the bytes of the last announcement each time, but the read-ahead
  now grows to the prefetcher's whole budget (half the HTTP block cache, 32 MiB by default) instead
  of a quarter of it. On the 101 MB `buildings_est` file at 4 threads a whole read takes 39 requests
  in 9 rounds instead of 79 in 14 (GDAL: 12 requests), and from AWS S3 at ~174 ms it takes 12.8–16.7
  s instead of 20.0–26.1 s (GDAL 11.8–12.3 s). Values are unchanged (#1682).
- Zarr writes are about twice as fast: a write builds each chunk from the raster's samples instead
  of from a little-endian copy of the whole raster, fills only the chunks past the array's edge with
  the fill value, and compresses ZLIB and GZIP chunks with terrio's Deflate compressor (libdeflate's
  parsing, as the GeoTIFF writer) instead of flate2's miniz backend. On one thread, writes of the
  4096 x 4096 matrix fixtures take 0.9–1.1x GDAL 3.13.3's time, where they took 1.6–4.9x.
  Uncompressed and Zstandard stores are byte-identical to before; ZLIB and GZIP chunks are new valid
  streams that decode to the same values, about the size of GDAL's (#1683).
- `terrio.calc` and `terrio calc` evaluate expressions faster, mostly on one thread: rows are
  processed in chunks small enough for an expression's temporary arrays to stay in a core's cache,
  each floating-point function (`sqrt`, `log`, `sin`...) has its own loop, integer operations run in
  64-bit arithmetic for every type but uint64, and results are written into the output band
  directly. Values are unchanged. On the perf matrix's `calc` case (`sqrt(abs(A)) * 2 + A / 3` on a
  4096 x 4096 Float32 raster), one thread now takes 0.82x `gdal_calc.py`'s time, where #1278
  recorded ~3.1x (#1685).
- Windows of a tiled JPEG 2000 file on disk that share a tile read its bytes once: a window that
  covers a tile in part keeps the tile's bytes in the block cache (`TERRIO_CACHEMAX`) for the
  reader's next windows, when they take at most a quarter of the cache and at most 16 MiB. Sixteen
  512 x 512 windows spread over a 4096 x 4096 file in 1024 x 1024 tiles read 20.8 MB instead of 41.5
  MB, as GDAL's 21.3 MB. Values are unchanged (#1690).
- Warps in GDAL's chunk-dependent reproduction mode (`grid_invariant=False`,
  `TERRIO_WARP_GRID=GDAL`) run faster without changing a value: a row samples each point that falls
  inside its chunk's window on the first try without the general loop's per-pixel checks, when the
  run has no source masks, no guessed window and no per-pixel outputs besides the bands, and the
  bilinear kernel samples a point whose four taps lie inside the window without the clamped floor
  and edge bookkeeping. On one thread, nearest takes 0.82x main's time, bilinear 0.66x, cubic 0.88x;
  outputs are byte-identical to main's (#1692).
- An open Zarr array now keeps, for later windows, the chunks its windows cover in part up to a
  quarter of a raised block cache (`TERRIO_CACHEMAX`/`GDAL_CACHEMAX` above 64 MiB), where it kept at
  most 16 MiB whatever the cache's size. Under the default 64 MiB cache, or any smaller one, nothing
  changes. With a 512 MiB cache, 16 windows over a 12-band cube stored one band per chunk read each
  chunk once: 337.7 → 89.8 MB locally (89.5 MB needed, GDAL 357.3 MB) in 0.74x main's time, and over
  HTTP 626 → 194 requests in 0.44x main's time (#1697).
- A remote Zarr v2 store without consolidated metadata (`.zmetadata`), opened again in the same
  process, requests only its data and its `.zmetadata`. Its other metadata documents, and those it
  found missing, now come from the process-wide cache as other stores' do. `.zmetadata` is still
  requested at each open, so that a store opened while it was being written gets its consolidated
  metadata once that is written. An S3 store whose bucket region terrio learned from a redirect also
  sends its requests to the regional endpoint from the first request of a later open. The region is
  kept until `clear_http_cache()`, as GDAL 3.13.3 keeps it until `VSICurlClearCache` (#1696).
- Zarr reads take less time and memory: a Blosc Zstandard block is decoded straight into the chunk
  by the thread's Zstandard decoder, reused from stream to stream, and a window whose stored order
  is already the window's (north up, rows contiguous, the bands asked one after another) is decoded
  into its values in place, with no byte region copied into them. On one thread, whole reads of the
  matrix's 4096 x 4096 Float32 Blosc stores take 0.50x (blosc+zstd+bitshuffle) and 0.74x
  (blosc+lz4+shuffle) main's time, now 0.77x and 0.77x GDAL 3.13.3's; peak memory falls from 143 to
  83 MB. Values are identical to main's (#1699).
- terrio-js reads peak lower when they return GeoJSON: `terrio-js/geoparquet` full reads of the perf
  matrix's files peak 25–58 MB lower (polygons 767 → 742 MB, points 805 → 747 MB, lines 730 → 705
  MB), in the same time and with the same output. The module's wasm memory, which never shrinks,
  grows by about 1.2 MB for a small read instead of 9.7 MB. `toGeoJSON` in the full module shares
  the code; its peak was not measured separately (#1715).
- Zarr zlib and gzip chunks, and Blosc's zlib blocks, decode about 1.3x faster: a one-thread full
  read of a 4096 x 4096 float32 store in 512 x 512 chunks takes 129 ms (zlib) and 131 ms (gzip)
  where it took 169 and 170 ms, against GDAL's 140 ms. Decoded values are unchanged, and chunks read
  as before: a gzip chunk is its first member, what follows it unread (#1718).
- A copy of a GeoTIFF to a GeoTIFF or COG (`terrio.convert`, `terrio convert`, `LazyRaster::write`)
  now holds two strips at a time and, reading its strips as whole rows of the source's blocks, keeps
  none of the chunks it reads in the block cache: copying the 2 GiB 32768×32768 UInt16 COG to a
  tiled DEFLATE GeoTIFF peaks at 227–237 MiB under a 256 MiB memory limit (was 400–408) and
  completes under a 256 MiB cgroup cap, where main is killed even at 288 MiB. Uncapped it peaks at
  323–333 MiB (was 608–618). Output is byte-identical (#1721).
- A remote GeoParquet open now takes 2 sequential requests where it took 3 to 4. After the first
  request gives the file's length, one request fetches the whole blocks of the file's last 512 KiB
  (8 blocks when `TERRIO_HTTP_BLOCK_SIZE` is under 64 KiB; the last block alone with blocks of 512
  KiB or more). That covers the footer's last 8 bytes, its metadata and the page index, which used
  to take a request each, one after another. Values are unchanged. Behind 170 ms per request, the
  first batch arrives 0.17–0.33 s sooner, and whole reads finish 0.16–0.33 s sooner (#1700).
- A single S3 file (a GeoTIFF or any other range read, a whole document, a streamed whole read), an
  object stat or a bucket listing opened in a bucket whose region an earlier request learned from a
  redirect (`x-amz-bucket-region`) now sends its requests to that region from the first, as remote
  Zarr stores and STAC objects do since #1696: a later file of a bucket in another region than
  `AWS_REGION` takes one request to open instead of two. A file of a bucket that has moved since is
  followed to its new region, which is kept instead (#1717).

### Other changes

- Upgraded `parquet` and the `arrow-*` workspace dependencies from 58.4.2 to 60.2.0, removing the
  transitive `thrift` 0.23.0 dependency (CVE-2026-82458, CVE-2026-58389) from `Cargo.lock` and the
  built wheels, with MSRV 1.90 and WebAssembly support unchanged (see Breaking changes) (#1644).
- The playground loads terrio-js 0.13.1 from npm, now that it is published, instead of 0.12.0 (it
  skipped 0.13.0), so it runs the latest release (#1606).

## 0.13.1 (2026-12-09)

### Breaking changes

- **Behavior:** on the TIFF-sidecar overviews of raw rasters, `level_band_nodata` now returns
  `None` instead of an infinity for a Float32 nodata beyond the Float32 range; callers that tested
  for an infinite nodata there see `None` (#1597).

### Features

- Rust callers can get a raster band's nodata as the band's pixels actually hold it, so masking
  nodata by comparing pixel values works. A Float32 band whose nodata is declared as `-9999.9`
  stores `-9999.900390625`; when the declaration comes from metadata such as PAM, `band_nodata`
  returns `-9999.9` and finds no matching pixels, while the new
  `LazyRaster::band_nodata_for_type`, `level_band_nodata_for_type` and `band_nodata_f32` return
  the stored value. They return `None` when no pixel of the band's type can hold the declared
  value (a fraction or out-of-range value for an integer band, or a finite value beyond the
  Float32 range declared in metadata such as `.aux.xml`) (#1597).

### Fixes

- Relative hrefs resolve against Windows base paths that mix `/` and `\` separators (for example
  `C:/runs/unit\out\c.vrt`), so a VRT whose `relativeToVRT` sources climb out of its directory
  (`../library/a.tif`) opens instead of failing with "file not found". Verbatim (`\\?\C:\...`)
  and UNC (`\\server\share\...`) bases keep their prefix, and `..` stops at the drive, share or
  filesystem root instead of climbing past it (#1580).
- The release workflow queries the crates.io sparse index with retries instead of the
  rate-limited REST API, and waits for newly published crates to appear there before publishing
  the crates that depend on them (#1589).

### CRS engine (terrio-crs 0.3.3)

- `terrio-crs` 0.3.3 gives `ESRI:102404` (`NAD_1983_CORS96_UTM_Zone_4N`) UTM zone 4N's area of
  use (Alaska between 162°W and 156°W, as `EPSG:2134`) in every CRS listing and lookup across Rust,
  the CLI, Python, JavaScript/WASM and the `terrio-crs` npm package; it reported another zone's
  before (#1596).

### Performance

- Concurrent windowed GeoTIFF reads of files with many small strips (such as one-row planar LZW
  strips) batch block cache lookups and inserts, use O(1) LRU lists, claim contiguous chunk runs
  per worker and reuse decode worker threads instead of spawning a thread per window (#1592).
- Multi-band warping and `WarpedVRT` reads, bilinear downsampling especially, share tap ranges and
  weights across unmasked bands, avoid out-of-line `floor`/`ceil`/`round` calls, and write
  same-type `RegionWarp` outputs straight into their typed buffer without `f64` staging (#1602).
- `terrio-js/geoparquet` reads a whole GeoParquet file with 14% fewer bytes and 29% less peak
  memory: a read of every column no longer fetches the covering `bbox` column (55.1 MB to
  47.2 MB on the performance matrix's polygon fixture), and GeoJSON is built a record batch at a
  time (peak 1.09 GB to 0.78 GB). `terrio-js` `openUrl` GeoParquet reads share the saving; the
  output is unchanged (#1594).
- `terrio-js` and `terrio-js/zarr` read the inner chunks of a Zarr shard in runs of nearby chunks
  of up to 1 MiB per request, as the Python module and Rust API do, instead of one request per
  chunk: one 512 x 512 window of the matrix's sharded store over HTTP takes 8 requests (12
  before) and 16 windows take 82 (132 before), with unchanged values (#1595).

### Other changes

- `terrio-js` and `terrio-crs` share one WebAssembly CRS binding implementation
  (`js/crs-bindings`), so CRS options, validation, formatting and error messages, including
  non-finite numeric options such as `sCoordEpoch: NaN`, stay identical across both npm packages
  (#1583).
- The performance matrix's `--js` run times the full `terrio-js` package beside the lean modules,
  geotiff.js, zarrita, hyparquet, the Python module and GDAL, reads the `cold` and `s3` sources,
  and `--js-web` adds `terrio-js/threads` and `terrio-js/memory64` (#1599).

## 0.13.0 (2026-12-08)

### Breaking changes

- **Breaking (Rust):** removed the `wbraster` dependency and its `terrio::wbraster` re-export.
  Migrate `wbraster::*` imports to `terrio::raster::*` (including `terrio::raster::CrsInfo` and
  `terrio::raster::RasterError`, or the crate-root re-exports `terrio::Raster`,
  `terrio::RasterConfig`, and `terrio::DataType`). Minimal builds compiled without optional
  feature gates (`sqlite`, `zarr`, `jp2`) now return `Error::Unsupported` for those drivers
  instead of falling back to `wbraster` (#1567).
- **Behavior:** the native GeoPackage writer no longer renames a field that has the name of the
  primary key column (`fid`, ignoring case) when it cannot supply the keys (a non-integer field, or
  integer values that are duplicated or null): the write now fails with `InvalidArgument`
  (`InvalidArgumentError`, a `ValueError` subclass, in Python) naming the field, matching GDAL 3.12.
  Pass `FID=<name>` to name the key column otherwise and keep the field (#1560).
- **Behavior:** Zarr writes now validate `ZLIB_LEVEL`, `GZIP_LEVEL`, and `ZSTD_LEVEL` creation
  options and refuse out-of-range or non-numeric values before creating anything, even when
  `COMPRESS` is unset, matching GDAL 3.13.3; malformed levels were previously ignored (#1578).
- The `--json-usage` catalog's `schema_version` is `0.1.28`, up from `0.1.27` in 0.12.0 (#1560).

### Features

- Zarr writes accept GDAL's `ZLIB_LEVEL` and `GZIP_LEVEL` (1–9, default 6; `COMPRESS=ZLIB` is
  supported only in v2, not v3) and `ZSTD_LEVEL` (1–22, default 1) creation options across v2 and
  v3, compressing with the chosen level (without the `libzstd` feature, or on WebAssembly even with
  `libzstd` enabled, the pure-Rust encoder compresses `ZSTD_LEVEL` above 4 at level 4 while
  recording the requested level) and recording it in array metadata as GDAL 3.13.3 writes it
  (#1578).
- Plain Python `terrio.convert` calls to a GeoTIFF or COG now stream inputs read by window
  (GeoTIFF, JPEG 2000, PNG, JPEG, ERDAS Imagine, VRT, and raw layouts) a strip of rows at a time
  via `terrio::open_raster_by_window`, matching `terrio convert`, keeping the input's mask and
  leaving ungeoreferenced inputs without a geotransform (passing `srcwin` or `overview` skips the
  strip path and reads the selected window into memory, so a full-extent `srcwin` can load the
  entire raster). Under a cgroup or `RLIMIT_RSS` memory limit, streamed operations shrink strips to
  a sixteenth of usable memory (at least 1 MiB, still whole block rows) and streamed GeoTIFF writes
  flush and `fdatasync` regular files incrementally to reduce working memory and dirty page-cache
  use (this reduces memory pressure rather than guaranteeing total memory stays under the cap)
  (#1565).
- Added the standalone `terrio-crs` WebAssembly/npm package (`js/crs`), exposing terrio's
  coordinate reference system engine (`transformPoints`, `describeCrs`, `listCrs`, `crsToProjjson`,
  `crsToProj4`, `crsToProj4Gdal`, `crsToWkt1Strict`, `registerGrid`, `takeWarnings`, `version`,
  `epsgVersion`) along with `crs.json`, the catalog of 12,744 EPSG, ESRI, and IAU_2015 CRSs as
  plain JSON (`terrio-crs/crs.json`). Published at the `terrio-crs` crate version once bootstrapped
  on npm (#1574).
- Terrio now owns its in-memory raster data model (`terrio::raster::*`) and legacy AIG, DTED,
  GRASS ASCII, PCRaster, Surfer (`DSAA`/`DSRB`), and fallback Esri ASCII codecs directly, removing
  the `wbraster` dependency and clearing all nine previously ignored RustSec advisories (from the
  removed transitive `zip 8.6.0` and `ruzstd 0.8.3` crates) so `cargo audit` passes with zero
  ignores (#1567).
- GeoPackage outputs accept GDAL's `FID` layer creation option (`terrio convert --lco FID=gpkg_fid`,
  `options={"FID": "gpkg_fid"}` in Python, `VectorWriteOptions::fid_column` in Rust) to choose the
  primary key column name. Fields renamed because of a geometry-column or case-only collision now
  emit a warning (`UserWarning` in Python) (#1560).

### Fixes

- `clip_vector` and `terrio vector-clip` return polygons lying wholly inside the clipping region
  with all their vertices and preserve vertices sitting exactly on a clipped polygon's boundary
  that are collinear with their neighbours, matching `gdal vector clip` (GDAL 3.13.3, GEOS)
  (#1579).
- Updated `geo` to `0.34.0` (sharing `rstar 0.14`) and bumped `heapless` (`0.9.4`), `rustix`
  (`1.1.6`), and `pin-project-lite` (`0.2.19`), clearing 20 `cargo audit` warnings
  (`RUSTSEC-2026-0574` through `RUSTSEC-2026-0582` in `heapless`, `RUSTSEC-2026-0486` in
  `rustix`, and yanked `pin-project-lite 0.2.17`) (#1581).
- Polygon reads and writes preserve consecutive copies of the first ring vertex, including
  degenerate mesh faces. GeoPackage and FlatGeobuf now retain `[A, B, A, A]` and `[A, A, A]`
  exactly rather than dropping their final point (#1563).
- DTED reading and writing now use MIL-PRF-89020B 16-bit big-endian sign-magnitude elevation
  encoding, the DTED writer computes MIL-PRF-89020B record checksums (readers do not validate
  stored checksums), and Surfer ASCII/7 (`DSAA`/`DSRB`) readers apply cell-center georeferencing
  matching GDAL 3.12 (except for single-cell DSAA axes without a PAM transform, where terrio
  assigns unit spacing while GDAL leaves them unreferenced) (#1567).

### Other changes

- Added the `warped-vrt` case (single- and multi-threaded reads of a warped mosaic VRT) to the
  performance matrix (#1564).
- Updated the playground to `terrio-js` 0.12.0 (#1559), switched CI fixture downloads for
  `proj-datumgrid-1.8.zip` to OSGeo's GitHub release asset (#1569), and removed the stale `tar`
  entry from `js/build.mjs`'s `memory64` patch list (#1576).

## 0.12.0 (2026-12-06)

### Breaking changes

- **Behavior:** Zarr writes now honour GDAL's `COMPRESS` creation option (`--co COMPRESS=ZSTD`,
  `options={"COMPRESS": "zstd"}`), which was silently ignored, so stores written with it are now
  compressed. A codec the Zarr writer does not support is refused (#1493).
- **Breaking (Python):** a vector `convert` given raster creation options (such as `COMPRESS` to a
  GeoPackage or CSV output) now raises `InvalidArgumentError`; it used to ignore `options` for a
  vector input. Vector writers now take layer creation options there, as `--lco` does (#1554).
- **Behavior:** new 4-band (and 3-band UInt16) JPEG XL GeoTIFFs written under terrio's default
  `PHOTOMETRIC=MINISBLACK` hold gray plus optional channels, as libtiff writes them for GDAL,
  instead of RGB(A). Pass `PHOTOMETRIC=RGB` for RGB(A); files already written read as before
  (#1507).
- **Behavior:** WFS 2 services are paged only when they advertise `ImplementsResultPaging`, as GDAL
  3.13.3 does; set `WFS_PAGING=YES` to restore paging for a server that honours `STARTINDEX`
  without advertising it (#1532).
- **Behavior:** a schema-less GML property written with a leading zero (`0025`) is now a String,
  as in GDAL, not Integer `25`. Cast after reading, or supply an `XSD` that declares the type
  (#1530).
- **Behavior:** contour lines are written in `gdal_contour`'s order (IDs, direction and vertex
  order match GDAL 3.13.3) instead of grouped by level (#1508), and levels come from the band's
  `STATISTICS_MINIMUM`/`STATISTICS_MAXIMUM` metadata when both are present (#1485).
- **Behavior:** `unscale` of a VRT now applies the scale and offset the VRT declares, as
  `gdal_translate -unscale` does; it used to leave the values unchanged (#1470).
- **Behavior:** a CSV whose WKT column mixes `SRID=n;` prefixes, or mixes prefixed and plain WKT,
  reads with no CRS and a warning instead of the `.prj` or WGS 84 inference (#1529).
- **Behavior:** an overview refresh over an extent is refused for a raster without a geotransform,
  as GDAL refuses it (#1515), and refreshing a paletted GeoTIFF's internal overviews with
  `average` is refused like building them (#1456).
- **Behavior:** `terrio translate` copies the input's dataset metadata items as `gdal_translate`
  does, instead of keeping only `AREA_OR_POINT` (#1553).
- The `--json-usage` catalog's `schema_version` is `0.1.27`, up from `0.1.18` in 0.11.0, for the
  new options below.

### Features

- Raster formats:
  - ERDAS Imagine (`.img`, HFA) rasters are read lazily tile by tile, with internal, `.rrd`,
    `.aux` and `.ovr` overviews in GDAL's order, `.ige` spill files and every HFA pixel type
    (#1452), and report the dataset and band metadata GDAL stores in them (#1506).
  - Non-interlaced PNG and baseline/progressive JPEG are read lazily by rows, with JPEG's
    DCT-scaled 1/2, 1/4 and 1/8 sizes as overviews with GDAL 3.13.3's dimensions (#1449).
  - GDAL-built `.ovr` overview sidecars are read for every local raster format, not only GeoTIFF
    and EHdr (#1453). External overviews can be built (#1456) and refreshed over an extent (#1515)
    beside read-only rasters of any format terrio reads, leaving the source untouched.
  - GeoPackage tile pyramids with WebP tiles are read, and a GeoPackage opened by window decodes
    only the tiles it covers, with its lower zoom levels as overviews: a 512 x 512 window of a
    4096 x 4096 pyramid takes 0.02 s and 39 MB instead of 0.38 s and 616 MB (#1491).
  - NetCDF-4 files can be created incrementally, updated by compressed window and appended along an
    unlimited dimension, in Rust, Python and CLI/MCP (#1443).
  - JPEG 2000 files' GDAL metadata box is read, and written with `WRITE_METADATA=YES` (#1517).
- Raster metadata:
  - Bands expose color tables, category names and raster attribute tables from PAM `.aux.xml`,
    GeoTIFF `GDAL_METADATA` and Imagine descriptor tables (#1455), with per-band color tables in
    Rust (`band_color_table`), Python, JavaScript (`bandColorTable`) and `terrio info` (#1481).
  - Band descriptions, scales, offsets, units and metadata domains are read from `.aux.xml`
    sidecars (#1472) and from VRTs (#1470). `terrio info` reports band `offset`, `scale` and
    `unit` as `gdalinfo -json` does.
- Raster operations:
  - `warp` supports source and destination alpha bands (`--srcalpha`, `--nosrcalpha`,
    `--dstalpha`; `src_alpha`/`dst_alpha` in Python; `srcAlpha`/`dstAlpha` in JavaScript), and
    warps RGBA rasters byte-identically to `gdalwarp` by default (#1445).
  - `contour` writes polygons between levels, as `gdal_contour -p` (`--polygons`, `--amin`,
    `--amax`), takes exponential levels (`--exp-base`) and `min`/`max` fixed levels (#1485), and
    contours a DEM larger than memory by reading it in row strips (#1508).
- Vector formats:
  - Rust FlatGeobuf writer with a fixed schema and an explicit spatial-index policy (#1447), and
    `FeatureCursor` APIs for FlatGeobuf and GeoPackage that scan attributes in byte-bounded batches
    and load selected geometries later (#1448).
  - GML takes GDAL's `SWAP_COORDINATES`, `INVERT_AXIS_ORDER_IF_LAT_LONG`, `GML_FIELDTYPES` and
    `XSD` open options (#1530), and local GML feature collections are read as a stream: a 472 MB
    export converts to CSV in about 200 MB instead of 4 GB (#1533).
  - WFS reads work with MapServer, GeoServer and geoportal2 services as GDAL 3.13.3 reads them,
    with new `WFS_VERSION` and `WFS_SRSNAME` open options; `--limit` and `--spat` become the
    GetFeature `COUNT` and `BBOX` (#1532).
  - CSV output takes `--lco GEOMETRY=AS_EWKT` (a terrio extension) for PostGIS extended WKT with
    the layer's EPSG SRID, and CSV reads take the CRS of a consistent `SRID=n;` prefix (#1529).
  - TopoJSON array properties are typed as GDAL's list fields (#1471).
  - `terrio convert --nlt NONE` and the new `terrio sql --nlt NONE` drop the geometry as `ogr2ogr
    -nlt NONE` does, and a GeoParquet attribute query then fetches no geometry column (#1555).
  - Python's vector writers take layer creation options in `options={...}` and JavaScript's
    `toBytes` in `creationOptions`, as `--lco` does (#1554).
- Threads: `terrio::with_thread_limit` in Rust and `with terrio.thread_limit(n):` in Python scope
  native parallelism to one call; `terrio.set_max_threads`/`terrio.max_threads` set and read the
  process budget, and the CLI takes a global `--threads N` (#1451).

### Performance

- Windowed JPEG 2000 reads over HTTP fetch only the tile-parts of the tiles they cover, using
  `TLM` markers when present (#1442).
- Reading one OpenStreetMap PBF layer decodes only what it needs: `points` of the Luxembourg
  extract takes 0.25 s instead of 1.4 s and peaks at 356 MB instead of 1,227 MB (#1539).
- Converting a remote FlatGeobuf streams from one copy without its index: 151 MB to GeoPackage
  peaks at 112 to 128 MB instead of 1.33 GB (#1538).
- GeoParquet bbox reads through the Arrow stream skip the columns of row groups with no rows in
  the box: 32 MB in 31 requests instead of 55 MB in 52 for a 1% bbox over HTTP (#1492).
- GRIB readers of one file decode each band once, over HTTP too: 4 threads take 412 ms instead of
  1,425 ms locally and transfer 10.3 MiB instead of 40.7 MiB remotely (#1541).
- terrio-js in Node.js, Deno and Bun fetches a run under 2 MiB in one request, as the native client
  does: 31 requests instead of 69 for a 16-window COG read (#1540).
- On Linux, the `terrio` command backs buffers of 4 MiB or more with transparent huge pages, as the
  Python package does, halving minor page faults; Rust programs can opt in with
  `terrio::HugePageAllocator` (#1537).
- A quick `terrio mcp` tool call answers within milliseconds of its command exiting instead of at
  the next 50 ms check: 60.1 to 31.3 ms for a small `info` (#1478).

### Fixes

- Hardening of fork safety, CLI/MCP resource bounds, JavaScript/WebAssembly runtime guards and
  expression parser recursion, with SQL, GRIB2 and xarray parity fixes (#1454).
- Int64/UInt64 TIFF nodata is compared exactly in masks and resampling: `2^53 + 1` is no longer
  confused with `2^53` (#1446).
- 3D polygon rings whose closing edge is vertical keep their closing vertex in every vector writer
  and reader (#1544).
- JPEG reads recover from a broken restart interval as libjpeg does, so pixels match GDAL's
  (#1556).
- A remote GRIB reader shares decoded bands only with readers of the same file version, and a read
  after the file changed on its server fails instead of mixing versions (#1552).
- A `STACIT:` mosaic keeps its eager-only items within the eager budget as a whole (#1505), and a
  VRT's working-set limit counts memory its open sources keep between reads (#1516).
- HTTPS reads from legacy-TLS servers fail with an error that names the cause and the remedy
  (#1531).
- An `XSD` open option naming a directory is refused as "not a regular file" on Windows too
  (#1545). The `.rio` accessor type-checks under rioxarray 0.23 and xarray 2026.12 (#1519).

### CRS engine (terrio-crs 0.3.2)

- `terrio-crs` 0.3.2 exports Robinson projections (`+proj=robin`, WKT 1 and 2, `ESRI:54030`,
  `ESRI:53030`) as PROJJSON, and writes ESRI identifiers for ESRI CRSs that declare or are built
  from their ESRI code (#1441).

### Benchmarks

- The performance matrix now compares against GDAL:
  - reads of JPEG 2000 (#1458), netCDF and HDF5 (#1466), GRIB2 (#1467), OpenStreetMap PBF
    (#1468), Shapefiles in CP1251, CP932 and LDID-declared GBK (#1474), and a GeoTIFF larger than
    a worker's memory cap with `--memory-max` (#1494);
  - clip and buffer of valid polygons (#1469), and the geometry column name of vector writes
    (#1459);
  - terrio's command line against GDAL's programs, process start included (#1475), over HTTP and
    as a native binary (#1526), and terrio's MCP tool calls (#1476).
- New sources and runners: `--bandwidth-mbps` (#1473), `--source s3` (#1480), `--source s3-public`
  (#1522), `--rust` through terrio's Rust API (#1528), and `--js` for terrio's WebAssembly modules
  against geotiff.js, zarrita and hyparquet (#1527). `perf_matrix.py counts` compares a pull
  request's I/O exactly with the base build (#1477).
- Both tools get one 64 MiB remote cache budget, and every sample starts with cold in-process
  caches (#1523). GDAL's GeoArrow `where` cases now return the matching rows (#1536), and the docs
  record why HTTP/2 is not measured (#1518).
- `scripts/conformance.py` gains a `png-jpeg-reads` suite comparing lazy PNG and JPEG reads with
  GDAL at a tolerance of 0 (#1503).

### Other changes

- The JPEG driver moved out of the PNG driver (#1504), and the JPEG decoder became a `jpeg/`
  module sharing one marker-segment parser (#1524); no behavior change.
- Flaky tests made robust: the WarpedVRT GIL test (#1543), the remote FlatGeobuf stream test
  (#1548) and the MCP quick-call test (#1551).

## 0.11.0 (2026-11-30)

### Breaking changes

- **Behavior:** a COG of three Byte bands compressed with JPEG is now written as YCbCr, like GDAL's
  COG driver, instead of RGB. On a 4096 x 4096 RGB fixture the file drops from 12.5 MB to 3.3 MB
  (GDAL: 2.7 MB). Pass `PHOTOMETRIC=RGB` to keep RGB (#1333).
- **Breaking (CLI):** options that take several values in one occurrence (`--srcwin`, `--scale`,
  `--tr`, `--te`, `--ts`, `--projwin`, `--a-ullr`, `--outsize`, `--bounds`, `--z-range`, `--spat`,
  `--dst-transform` and the like) now refuse a second occurrence ("cannot be used multiple times")
  instead of concatenating the values. The `--json-usage` catalog reports them as `action: "set"`,
  `repeatable: false` (#1346). Its `schema_version` is `0.1.18`, up from `0.1.14` in 0.10.0.
- **Breaking (Python):** `terrio.rio.stack(dst_path=writer)` no longer closes a `DatasetWriter`
  the caller passed, matching `merge` and `rasterize`; close it yourself to flush the file (#1401).
- **Breaking:** Average and RMS translations of paletted rasters with partial output coverage, an
  output type change, scaling or exponents now return `Unsupported` instead of averaging palette
  indices (#1409).
- **Behavior:** loaded GDALG definitions discard embedded write and named-checkpoint destinations
  by default, in Rust, the CLI, Python and JavaScript. Remote VRT definitions are limited to 64 MiB
  of XML, may not name local sources and need explicit consent to use ambient credentials (#1373).
- **Behavior:** a WHERE query on a GeoPackage on disk now succeeds when pages of another table in
  the file are corrupt, where it used to fail (#1393).
- **Behavior:** under `GDAL_DISABLE_READDIR_ON_OPEN=EMPTY_DIR`, `terrio info --hist` no longer uses
  the range and histogram stored in an `.aux.xml` sidecar, as GDAL reads no sidecar then (#1307).

### Features

- Hyperspectral I/O behind the `hyperspectral` Cargo feature (on in the default Rust build, the
  CLI, the Python wheel and the full `terrio-js`; off in minimal Rust builds and `terrio-js/core`):
  lazy inspection, wavelength selection, spatial cropping, EMIT GLT orthorectification, spectral
  signatures, and GeoTIFF/COG/NetCDF-4/Zarr export for EMIT, PACE OCI, NEON AOP, PRISMA L2D, Planet
  Tanager, AVIRIS, EnMAP, DESIS and Wyvern, in Rust, CLI/MCP, Python and WebAssembly (#1416).
- Warping reports progress and can be cancelled. `WarpOptions.progress` is a callback that receives
  the fraction done (nondecreasing, within [0, 1]); returning `false` cancels with
  `Error::Cancelled`. It covers `warp`, `warp_lazy`, `warp_lazy_many`, `warp_sources`, `warp_paths`
  and the streamed `warp_to_path` (#1397). Python and JavaScript `warp` take the same callback,
  and an exception raised in it propagates unchanged (#1428).
- Converting large vector datasets to PMTiles or MBTiles no longer holds every feature, every zoom
  level and the whole archive in memory: a 38 GB, 10.8 million feature GeoPackage converts without
  exhausting RAM (#1306).
- `LazyRaster` gains GDAL-style metadata accessors, `metadata_item(key, domain)` and
  `band_metadata_item(band, key, domain)`, for the default, `IMAGE_STRUCTURE` and `RPC` domains,
  including lazy GeoTIFFs; a public per-band `band_data_type`; `band_metadata()` for lazy TIFFs
  (it returned `[]`); and `sample_bits()` for in-memory rasters (it returned `None`). Translation
  keeps packed precision from eager inputs, such as 12-bit JPEG 2000 to GeoTIFF (#1396).
- `LazyRaster::approx_min_max(band)`, the lazy equivalent of GDAL's
  `ComputeRasterMinMax(bApproxOK=TRUE)`: the stored range when there is one, else the smallest
  overview of more than 2500 pixels, else a sample of blocks. Only the sampled blocks are read
  (#1307). It leaves out pixels a per-dataset mask (an internal mask or a `.msk` sidecar) marks
  invalid, as GDAL does (#1347).
- `GcpTransformer::residuals(&gcps)` returns each GCP's `(dx, dy)` in georeferenced units and
  `rms(&gcps)` their root mean square, `None` for an empty set (#1395).
- `terrio-crs` and `terrio::crs` add `lookup_crs(authority, code)`, a direct O(log N) lookup of one
  CRS without building the whole catalog (#1423).
- TLS handshake and certificate failures are reported as `Error::Tls`, apart from `Error::Http`
  (#1394). `TERRIO_HTTP_UNSAFESSL=YES` (or GDAL's `GDAL_HTTP_UNSAFESSL`) turns off server
  certificate verification, as in GDAL 3.13.3; such connections never share a pool with verified
  ones, and the option takes precedence over `TERRIO_HTTP_CAINFO` (#1398).
- Rust applications can set the native worker budget with `terrio::set_max_threads` before the
  pool starts. GeoTIFF chunk decoding and band copying share it, the calling thread included, and
  the setting survives fork (#1417).
- In `terrio-js`, nodata options (`warp` and `mosaic` `srcNodata`/`dstNodata`, `translate`
  `aNodata`, `rasterize`, `calc`, `proximity`, `createRaster` and the others) and burn and initial
  values keep `NaN`, `Infinity` and `-Infinity`, given as numbers or as `"nan"`, `"inf"` and
  `"-inf"`, instead of dropping them to `null`. Other numeric options refuse a non-finite value
  rather than read it as unset (#1345).
- The COG writer accepts GDAL's `LEVEL` option, the Deflate or Zstandard level (#1333).

### Performance

- Remote reads:
  - GeoTIFFs read over HTTP decode their tiles on the worker threads when the read's tiles fit in
    the block cache: whole reads are up to 2.5 times faster (JPEG 266 to 132 ms, WebP 473 to 191
    ms) (#1324).
  - Concurrent readers of one remote file share the requests in flight instead of requesting the
    same blocks again (#1389).
  - A remote GeoPackage (`terrio.open_stream(url)`, with or without `bbox=`, and streamed
    `terrio convert`) is read by range requests instead of downloaded whole: a bbox read of the
    perf-matrix files fetches 0.45 to 11.7 MiB instead of 146 to 236 MiB, 2.2 to 3.7 times fewer
    bytes than GDAL 3.13.3 over `/vsicurl/`. On a fast link, whole reads take longer than one
    download (#1371).
  - `terrio.sql` and `terrio sql` on a remote GeoParquet file pass a single-layer WHERE clause to
    the reader, skipping row groups by statistics: `id < 4000` over HTTP is 1.2 to 2.1 times faster
    on 9 of 10 matrix files (#1303). Reads with few decode threads prefetch row groups ahead, in
    14 rounds of requests instead of 40 for a whole 101 MB file at 4 threads (#1370).
  - An indexed remote FlatGeobuf bbox read fetches the header, the index nodes and the features
    by range requests instead of the whole file (#1328).
- Vector reads:
  - FlatGeobuf bbox reads of a file without a spatial index now keep only the matching features
    (they returned every feature) and peak at about 70 MB instead of 570 to 760 MB; local indexed
    bbox reads read 40 to 105 times fewer bytes (#1328).
  - A streamed bbox read of a local GeoPackage with an R-tree reads each page once: 15 to 92 times
    fewer bytes on Hilbert-ordered rows, 2.6 to 4.4 times fewer otherwise (#1356).
  - A WHERE query on a GeoPackage on disk streams the table and filters before decoding
    geometries: about 3 times faster, with peak memory down from 0.9 to 1.7 GB to about 120 MB
    (#1393).
  - Shapefile reads with a spatial filter use the `.qix` index and record bounding boxes; writing
    a shapefile over another removes a stale `.qix` (#1424).
- Raster reads:
  - GeoTIFF reads of LERC, LZW and floating-point-predictor tiles are faster: a whole 4096 x 4096
    Float32 LERC_ZSTD COG reads in 0.57 of its former time (#1321). JPEG decodes faster: 120.2 to
    98.9 ms for a one-thread read of a 4096 x 4096 YCbCr COG (#1390).
  - Blosc-compressed Zarr arrays decode faster (#1317), with AVX2 shuffles on x86-64 CPUs that have
    it (#1391). Sharded Zarr windows read the same bytes as GDAL, down from 1.32 to 1.35 times
    GDAL's (#1367).
  - A whole-image GeoTIFF read no longer keeps its decoded chunks in the block cache, and nodata
    masks are computed a strip at a time: a whole Sentinel-2 B04 COG read peaks at 340 MB instead of
    552 MB (#1368). Repeated TIFF mask windows reuse cached chunks (#1419).
  - Pixel-interleaved reads of several bands copy into their bands on several threads at 16
    threads and more (#1392).
  - Concurrent readers on several threads no longer push each other into serial work (#1332).
- Operations:
  - Coverage cleaning of 3,600 overlapping and gapped polygons takes about 0.7 s instead of 24 to
    29 s (#1348). `layer_algebra` intersections reuse cached polygon masks (#1310).
  - `calc` reuses arrays of the right type and writes each chunk in its own type: faster, with
    less memory, and bit-identical results (#1359).
  - Polygon rasterization tracks active edges by scanline (#1420).
  - The RPC transformer's DEM is a lazy, block-cached raster, so a large or remote DEM is read
    only where the transform needs it (#1349).
- The first CRS lookup of a process is faster in native builds: the EPSG table (#1319) and the CRS
  catalog (#1423) are embedded decompressed, and indexing allocates less (#1364). The native module
  is about 8 MB larger; WebAssembly is unchanged.

### Fixes

- Rasters:
  - GeoTIFF and COG writes match GDAL 3.13.3's color interpretation: `PHOTOMETRIC=RGB` reads back
    Red/Green/Blue, and YCbCr replaces the source's Undefined bands with Red/Green/Blue (#1333).
  - External average overviews match GDAL at every level for masked rasters built in several
    compressed levels and when a build requests levels the `.ovr` already has (#1336).
  - Tiled JPEG XL GeoTIFFs whose tiles hold noise beside a large uniform area, or images smaller
    than their tile, are now written readable (#1358).
  - Resampled VRT reads use the contributing source band's nodata or mask, as GDAL does, so a VRT
    without `<NoDataValue>` gets the valid-pixel average (#1406).
  - Average and RMS reads of paletted rasters return the index of the nearest palette color
    (#1409).
  - PNG and JPEG writes of a type the format cannot hold now warn, as GDAL does, in Python as a
    `UserWarning` and in the CLI on standard error. The files are unchanged (#1353).
  - `proximity`, `fill_nodata`, `contour`, `geolocation`, `sieve`, `calc`, `warp` cutlines and
    `rasterize` fix several edge cases: `UInt64` output, the selected band's nodata, `NaN` nodata,
    overflow and empty rings (#1309). EWKB with an SRID, sloped all-touched rasterize segments,
    signed 8-bit HFA nodata, PNG world files with non-ASCII extensions, large HTTP timeouts,
    relative redirects and `calc` `round()` are fixed too (#1400).
- Vectors:
  - GML list properties are read as GDAL reads them, as JSON arrays of `IntegerList`,
    `Integer64List`, `RealList` or `StringList`, instead of keeping only the last value (#1388).
  - GeoPackage text fields declared as JSON report `String(JSON)`, and writes keep the subtype
    (#1405).
  - CSV and MapInfo MIF readers number features from 1, and KML layers number theirs as GDAL's
    LIBKML driver does (#1430).
  - OGR SQL evaluates three-valued `AND`/`OR` with nulls and sorts `NaN` without panicking (#1309).
- Python:
  - `.terrio.crs` raises `CRSError` for an unreadable grid-mapping or Zarr CRS instead of returning
    `None`, and reads an EPSG code stored as a numpy integer (#1335). `CRS.from_user_input` reads
    integral NumPy scalars as EPSG codes (#1351).
  - `reproject` windows and the `.terrio` operations on south-up or east-to-west grids work on every
    `affine>=2.3` release (#1352).
  - `xarray.merge_arrays`, `open_rasterio(band_as_variable=True)`, rotated `WarpedVRT`,
    `rio.merge`, `rio.stack`, `rio.setenv(KEY=None)`, `rio.features.rasterize` and `pyogrio`
    fix edge cases (#1401).
  - `RegionWarp.source_window` releases the GIL (#1431).
- JavaScript: `SpectralCube.shape` is a `Uint32Array` in every module, including
  `terrio-js/memory64` (#1425).
- Reads from a rayon pool of the caller's own, such as a tile server reading a warped VRT in
  parallel, no longer fail with "cyclic or excessively nested VRT sources" (#1354).
- Hardening: SQLite overflow chains and cell pointers (#1343), allocation bounds and integer
  overflow across SQLite/GeoPackage, `.gdalg.json`, JPEG, Zarr, point clouds, PMTiles and
  TopoJSON (#1403), path containment and recursion limits across many readers (#1320), S3, STAC,
  VSI, Azure, Zarr, JPEG 2000, NetCDF and HDF5 inputs (#1318), and CLI, Python, JavaScript and web
  argument handling (#1322).

### CRS engine (terrio-crs 0.3.1)

- `terrio-crs` 0.3.1 adds `lookup_crs` (#1423) and makes `network::MAX_GRID_DOWNLOAD_BYTES` public
  (#1344).
- EPSG geocentric and geographic 3D CRSs are placed by the transformations PROJ 9.9.0 lists for
  them in each direction: WGS 84 (3D) into GDA94 (geocentric) now goes through WGS 84 (G1762), as
  in PROJ, 1.7 m from before. Between 3D CRSs, heights are kept across a 2D transformation at the
  WGS 84 end of a chain (#1301).
- Heights through a chain with a prime meridian rotation are kept as PROJ 9.9.0 keeps them: ETRS89
  (3D) at 100 m into NTF (Paris) came out at 57.84 m (#1434).
- Outside the area of every horizontal transformation, compound to geographic 3D or geocentric
  transformations without a geoid model use PROJ's geographic ballpark, as PROJ 9.9.0 does (#1433).
- Transformations whose datum operation leaves longitude and latitude unchanged keep the input's
  bits, signed zero included (#1418).
- WKT 2 `BOUNDCRS` to a WKT 1 `GEOGCS` target chains through the target's transformations; WKT 1
  `AXIS` directions count; WKT 2 parameters without a unit use the CS unit (#1308).
- `operation_at` names ballparks and ballpark vertical transformations as PROJ 9.9.0 does (#1350,
  #1362). Transverse Mercator with a negative scale reads as south-orientated, covering ESRI's
  South African Lo zones (ESRI:102470 to 102489). GeoKeys keep a geographic code whatever the
  linear unit, and a projected code rescaled to another unit gets no code (#1350).
- Grid files are read and downloaded within fixed bounds, downloads are checked before they enter
  the cache, and concurrent fetches of one grid no longer collide (#1344). Grid search paths ignore
  empty environment segments, and invalid units, GeoKeys and `GDAL_METADATA` items are refused or
  skipped (#1399).

### Benchmarks

- The performance matrix (`scripts/perf_matrix.py`, run on a pull request with `/perf-matrix`) now
  compares against GDAL 3.13.3:
  - reads of FlatGeobuf (#1323), GeoPackage feature tables (#1326), Shapefile (#1369), GeoJSON,
    GeoJSONSeq and CSV (#1436), GeoPackage tiles, PNG and WebP (#1439), and real public files
    (`geotiff-real`, `geoparquet-real`, #1360);
  - writes of GeoTIFF and GeoParquet (#1329), FlatGeobuf and GeoPackage (#1435) and Zarr (#1438);
  - operations: warp and terrain (#1330), rasterize and zonal statistics (#1365), polygonize and
    contour (#1366), and reproject, simplify, clip and buffer (#1437).
- It measures threaded reads at 1, 2, 4 and 8 threads and compares values by hash (#1327), reads
  from storage with `--source cold` (#1361), times GDAL in a second configuration with
  `--gdal-allcpus` (#1357), and reports each worker's own peak memory (#1363).
- `scripts/benchmark_zonal.py` takes `--polygons` and `--polygons-file` (formerly `--fields` and
  `--fields-file`) (#1372).

### Other changes

- The playground uses terrio-js 0.10.0 (#1304).
- Zonal statistics examples in the docs read `zones.gpkg` (#1372).

## 0.10.0 (2026-11-24)

### Breaking changes

- **Breaking (Rust API):** public structs gain fields: `VectorDataset::list_types` (#1047),
  `RasterWriteOptions::overview_data` and `metadata` (#1268), `VectorWriteOptions::preserve_fid`
  (#1227) and `WarpOptions::periodic_longitude` (#1099). A struct literal naming every field needs
  the new ones, or `..Default::default()` for the options.
- **Breaking:** PROJ strings with ellipsoid, datum or unit names PROJ does not know (`+ellps=foo`,
  `+units=feet`), or with unreadable origin parameters, are now refused instead of being read as WGS
  84, metres or 0 (#1062).
- **Breaking:** a deprecated EPSG code keeps its own definition, as PROJ gives it, instead of its
  replacement's (#1040). A WKT's declared root code is kept only when the WKT's content is that CRS
  (#1051).
- **Behavior:** the CRS tables move to the EPSG dataset v13.102 (PROJ 9.9.0), and CRSs are
  identified as PROJ 9.9.0 identifies them (#1077, #1119).
- **Behavior:** new external `.ovr` images of several bands are written band-separate
  (`INTERLEAVE=BAND`), as GDAL writes them (#1045).
- **Behavior:** without `libzstd`, Zstandard goes through `zrip`, and `ZSTD_LEVEL` now takes effect
  up to level 4 instead of always writing the fastest level (#1247).

### Features

- The `.terrio` xarray accessor runs terrio's raster operations: `dem`, `sieve`, `proximity`,
  `fill_nodata`, `reclassify` and `viewshed` return a DataArray on the input's grid (on a Dataset,
  each spatial variable), `polygonize`, `contour`, `footprint` and `zonal_stats` return a
  `terrio.Layer`, and `terrio.xarray.rasterize(src, like)` burns vectors on the grid of a DataArray
  or Dataset. Before, these operations took only paths or `terrio.Raster` objects, so xarray users
  wrote the array to a file first. (#1043)
- `.terrio.clip` (DataArray and Dataset) accepts a GeoDataFrame or GeoSeries, a vector file path or
  a one-layer `terrio.open_vector` result, a GeoJSON Feature or FeatureCollection, or a single
  geometry, besides an iterable of geometries and a terrio `Layer`. GeoPandas objects and files clip
  from their own CRS. Before, a GeoDataFrame or a FeatureCollection dict was iterated (yielding
  column names or keys) and failed, a GeoSeries lost its CRS, and a single shapely geometry raised.
  (#1044)
- Operations that take vector data now accept it in any form. Before, a `str` was always a path, and
  only Layers, VectorDatasets, GeoPandas objects, Arrow data and GeoJSON dicts worked. Now they also
  accept a `pathlib.Path`, a Shapely geometry or a list of geometries or Features, WKT/EWKT text,
  and `(xmin, ymin, xmax, ymax)` bounds. This covers `zonal_stats` zones, `warp`'s `cutline`,
  `rasterize`, `render`, the vector operations, `pixel_info`'s `position_dataset` and
  `PointCloud.overlay`, which before took only a path, `Layer` or `VectorDataset`. `clip_vector` and
  `update_raster` take a Shapely geometry or a GeoJSON dict as `geometry`. In `terrio.xarray`,
  `zonal_stats` and `rasterize` take any vector input, `clip` also takes WKT, bounds and Arrow data,
  and geometries without a CRS of their own are read in the array's CRS, as `clip` already read
  them. In JavaScript, `fromGeoJSON` and every operation's vector input take WKT, bounds arrays and
  geometry arrays. On the CLI and MCP, `warp --cutline` and the processing commands' vector input
  take WKT or GeoJSON text, as `gdalwarp -cutline` takes WKT. (#1067)
- `terrio.xarray`: `.terrio.zonal_stats` reduces cubes. On an array with dimensions besides its
  spatial ones (`time`, `band`...), it reduces every 2-D slice and returns a DataArray of dims
  `(geometry, ..., statistic)`. The `geometry` dimension is indexed by the zones' Shapely geometries
  in their own CRS, which is written as the grid mapping (`.terrio.crs`), and the zones' attributes
  are coordinates along it. A Dataset gives one such variable per spatial variable, all sharing
  `geometry`. Before, a 3-D array went to `terrio.zonal_stats` as bands, and a 4-D one raised. 2-D
  arrays and Datasets of 2-D variables still return `terrio.zonal_stats`'s `Layer`. (#1068)
- `terrio zonal-stats` writes zonal statistics as a cube: with an output ending in `.zarr` (or `-f
  Zarr`), it writes a Zarr v3 store with one variable, named after the store, of dims `(geometry,
  time, band, statistic)`, instead of one column per date, band and statistic. The zones are stored
  as CF-1.8 polygon geometries, with a CF grid mapping of their CRS, and their fields and FIDs are
  coordinates along `geometry`. xarray opens the store, and cf_xarray and xvec decode its
  geometries. In Rust, `terrio::ops::zonal_cube::zonal_cube` builds the cube from the zonal engine's
  labelled inputs, and `ZonalCube::write_zarr` writes it. Before this, statistics over a time series
  came only as wide columns such as `2024_07_01_B04_mean`. (#1071)
- Rasterization can now edit an existing DEM with elevation attributes from lines or polygons while
  preserving original pixels across the full raster extent. The new `--background RASTER` option
  copies the source pixels before burning attribute elevations in stored sample units; `--add`
  applies signed offsets to raise or lower existing heights. The same capability is available
  through CLI/MCP, Python (`background=`), JavaScript (`background`) and Rust (`rasterize_on`).
  (#1129)
- The npm package gains `terrio-js/cog`, a module that reads GeoTIFFs and COGs over HTTP and nothing
  else: `openCog(url, { blockSize, cacheSize, fetch, headers })`, then `read({ window, bands,
  overview })` returns one typed array per band. It is 1.00 MB (0.30 MB Brotli; #1054) against 2.56
  MB Brotli for `terrio-js/core`, the smallest module that read COGs before. A read sends the
  requests `openUrl` sends for it. Its CRS is the EPSG code of the GeoKeys; the CRS engine is not
  linked. It does not read JPEG XL GeoTIFFs: one opens, but its reads fail with "built without the
  `jxl` feature"; `terrio-js`, `terrio-js/core`, the CLI and Python read them. (#1053, #1054)
- The npm package gains `terrio-js/geoparquet`, a module that reads GeoParquet files over HTTP and
  nothing else: `openGeoParquet(url, { blockSize, cacheSize, fetch, headers })`, then `read({
  rowGroups, bbox, columns })` returns the GeoJSON FeatureCollection that
  `openUrl(url).read(options).toGeoJSON()` gives, with the same requests for `.parquet` URLs. It
  reads every codec terrio reads (Snappy, gzip, Brotli, LZ4, ZSTD), and its CRS is the EPSG code the
  file's `crs` names; the CRS engine is not linked. It is 3.27 MB (0.91 MB Brotli), against 7.85 MB
  Brotli for `terrio-js` 0.9.0 from npm, the only module with GeoParquet before. (#1246)
- `OVERVIEW_RESAMPLING=AREA_MATCHED` (`overview_resampling="area_matched"`, and `AREA_MATCHED_MODE`
  for categorical rasters) is a new Terrio overview method for rasters with nodata. It builds COG
  overviews, and GeoTIFF overviews at factors, whose valid cells cover the valid area of the
  full-resolution image. GDAL's `average` instead makes a cell valid when any of its source pixels
  is valid, so a thin or ragged extent grows at every level. A kept cell holds the mean of its valid
  pixels (or the most frequent valid class of the cells at the preceding level, with each child
  counted once). Each band records what its levels keep in two default-domain metadata items,
  `OVERVIEW_AREA_RATIOS` and `OVERVIEW_BASE_VALID_PIXELS`, which GDAL's COG and GTiff drivers copy
  along with the band. An unattainable rounded valid-cell target is refused rather than silently
  underfilled. These methods require one shared nodata value across all bands. Distinct per-band
  nodata declarations are refused because the overview TIFF images declare one shared sentinel. A
  raster without nodata is refused, as is one with a per-dataset mask, an alpha band, complex
  samples or source overviews to copy. Every other overview method writes the same bytes as before.
  (#1253)
- GeoTIFF and COG writes accept caller-supplied overview pixels through Rust, Python and JavaScript,
  and preserve explicit dataset metadata overrides even when source metadata domains are filtered.
  `OVERVIEWS=FORCE_USE_EXISTING` writes no generated levels when none are supplied or copied, and
  Python copies a VRT source's existing levels through arrays. (#1268)
- GeoPackage writes can preserve the numeric feature IDs supplied by a reader or Rust caller as
  SQLite integer primary keys. Enable `VectorWriteOptions::preserve_fid` in Rust, `--preserve-fid`
  in `terrio convert`, `preserve_fid=True` in Python, or `preserveFid: true` in JavaScript. The
  option defaults to off. (#1227)
- `terrio::signed_fid(&feature)` returns a feature's ID as the signed 64-bit integer of its source,
  so a GeoPackage row whose rowid is `-1` reads back as `-1` rather than `18446744073709551615`.
  (#1079)
- `terrio simplify` takes `--method douglas-peucker`, a port of JTS 1.20.0's
  `DouglasPeuckerSimplifier` without its repair step, alongside the existing topology-preserving
  default, with `--collapse keep|drop` for rings left with fewer than four points. Python's
  `terrio.simplify` and JavaScript's `simplify` take the same `method` and `collapse` options. The
  new `terrio.simplify_wkb` (Python), `simplifyWkb` (JavaScript) and
  `terrio::ops::simplify_dp::simplify_wkb_many` (Rust) simplify WKB directly, in parallel over
  features. Python accepts Arrow binary arrays or sequences of bytes. Each geometry keeps its byte
  order, ISO/EWKB type code, SRID, Z and M. Existing `simplify` calls behave as before. (#1254)
- `terrio.rio.env.defenv(**options)` starts a thread's default GDAL environment unless one is
  active, as `rasterio.env.defenv` does. The environment stays active until `delenv()`, and an
  environment that is already active keeps its options. Code that calls `rasterio.env.defenv()`,
  such as odc-stac in each of its read threads, previously failed with an `AttributeError` on
  `terrio.rio`. (#1175)
- `terrio.rio`'s `calculate_default_transform`, `WarpedVRT` and `reproject` from a band now accept a
  source that has a geotransform and no CRS: it is warped without reprojection, its geotransform
  mapping straight into the destination CRS, instead of raising `CRSError`. (#1080)
- Warps gain a `periodic_longitude` option. A geographic source covering exactly one turn of
  longitude stays periodic by default; with the option off, interpolation neighbours stay inside its
  stored columns, as for a regional source, so a field that is not continuous across the stored edge
  (longitudes, class codes, per-tile products) is no longer blended there. (#1099)
- Python, JavaScript and the CLI can now write the PROJ string GDAL writes for a CRS:
  `terrio._terrio.crs_to_proj4_gdal(crs)`, `crsToProj4Gdal(crs)` and `terrio crs CRS --proj4-gdal`,
  which call terrio-crs's `SpatialRef::to_proj4_gdal` (#1098). It is the string of
  `crs_to_proj4`/`crsToProj4` without `+type=crs`, and for an EPSG or ESRI code (or a WKT whose root
  names one) it adds what GDAL 3.13.3's `OSRExportToProj4` adds: the `+towgs84` of the CRS's single
  transformation to WGS 84, and a compound CRS's geoid model. `None`/`undefined` where
  `crs_to_proj4` is. The `terrio` crate's `crs::SpatialRef` gains `to_proj4_gdal` for them. (#1111)
- GeoJSON and GeoJSON text sequence properties holding arrays are now typed as GDAL's GeoJSON reader
  types them: `IntegerList`, `Integer64List`, `RealList`, `StringList`, or `IntegerList` of the
  `Boolean` subtype. Their values are JSON arrays of that type, converted as GDAL converts them. The
  new `VectorDataset::list_types` record holds each list field's type, and
  `VectorDataset::ogr_type(&layer, i)` (also `FeatureReader::ogr_type` for streams) returns it.
  `export-schema` reports these list types as `gdal vector export-schema` does, and gives boolean
  fields of GeoJSON layers GDAL's width of 1. This addresses #614 for GeoJSON; the GDAL fallback's
  lists remain (see #1047). (#1047)
- A `STACIT:` mosaic now warns, once and with a count, when it leaves out assets that lack the proj
  metadata to place them (GDAL drops them silently), and its bands carry the description, colour
  interpretation and metadata items that the asset's `bands`/`eo:bands` declare, as GDAL's STACIT
  driver gives them; `raster:bands` members are added as band metadata items and `unit` as the
  band's unit. (#1289)
- Rust callers can opt into GDAL integer-window nearest-neighbour resampling for whole-pixel
  windows. `WindowSampling::Integer` rounds and clamps the source window at each overview, including
  when a read descends through an external `.ovr` pyramid. Existing reads keep fractional sampling,
  including when all four window coordinates are whole numbers. (#1224)
- Add `RegionWarp::set_dst_gt`, which re-targets one warp to another destination grid while keeping
  the source and its transformer — the equivalent of `GDALSetGenImgProjTransformerDstGeoTransform()`
  re-targeting one GenImgProj transformer, as tile pipelines do per tile. Source windows and warps
  of regions of the new grid come out identical to a fresh `RegionWarp` made with that grid. (#1198)
- Let `RegionWarp::with_rpc` accept `impl Into<Arc<RpcTransformer>>`, so several warps share one
  transformer and one DEM load instead of each warp taking the transformer by value and reloading
  the DEM. A plain `RpcTransformer` is still accepted and wrapped in an `Arc`. (#1199)
- Add `RegionWarp::with_src_scale((f64, f64))`: the full-resolution source pixels each pixel of the
  warped source stands for, `(W / w, H / h)` for a `w` x `h` overview of a `W` x `H` raster. A GCP-
  or RPC-georeferenced source scales its pixel coordinates by it before transforming, as the warp of
  an overview level does; a geotransform source is unaffected. Invalid scales (non-positive,
  non-finite) are rejected by `warp()` before any output is allocated. (#1200)
- Expose `LazyRaster::geotransform_present()` and fix `has_geo_transform` for in-memory and windowed
  sources: a plain PNG/JPEG with no world file no longer reports a geotransform (previously `true`
  whenever GCPs were absent), matching `RasterDataset.geotransform_present` as set by the PNG
  driver. (#1201)
- Expose `LazyRaster::alpha_band()` and add `LazyRaster::read_band_mask(band, window, overview)`,
  which returns the mask GDAL's `GetMaskBand` would give for the band: internal/`.msk` masks where
  they exist, and for RGBA the alpha band as `alpha != 0` (`GMF_ALPHA` semantics) — previously
  `read_mask` only covered internal and `.msk` masks and `alpha_band()` was crate-private. (#1202)

### Performance

- `terrio warp` and `terrio.warp` are 2–3.5x faster per core: on one CPU, a 7200 × 7200 Copernicus
  DEM to UTM takes 0.55 s instead of 1.96 s with nearest, 2.7 s instead of 6.1 s with bilinear and
  3.1 s instead of 6.8 s with cubic. Outputs are unchanged, bit for bit. Single-thread warps had
  become 4–5x slower between 0.8.0 and 0.9.0, mostly from the per-pixel work of stable sampling
  (#847) and of the longitude rules added after it. (#1050)
- Cache the computed source window on `RegionWarp` and let `warp()` reuse it for the same region
  under the current destination grid, instead of transforming the region's pixels a second time,
  while still validating the window the caller passes. (#1207)
- Compute the four bilinear taps' source indexes from one base (`row0 + dy * width + x`) instead of
  calling `index()` twice per tap, once for the validity check and once for the value. Warp sampling
  behavior is preserved. (#1208)
- Reading Float32 and Float64 GeoTIFFs compressed with Deflate and the floating-point predictor
  (`PREDICTOR=3`, how Copernicus GLO-30 and many other DEMs are stored) is about 1.8–2x faster on
  one core, on par with GDAL. Values are unchanged. (#1052)
- Reading LZW-compressed GeoTIFFs is 1.2–1.3x faster on one core: a USGS 3DEP 1-arc-second tile
  (Float32, `PREDICTOR=3`) now reads in 0.134 s instead of 0.175 s, against 0.120 s for GDAL. Values
  are unchanged. (#1055)
- Zstandard is decoded and written with `zrip` instead of `ruzstd` when `libzstd` is off, as in the
  default builds and in WebAssembly: GeoTIFF chunks and strips, GeoParquet pages, Zarr chunks,
  PMTiles tiles, EPT tiles and the bundled CRS tables. ZSTD GeoTIFFs read 2.5 to 3.2 times as fast,
  `ZSTD_LEVEL` now takes effect up to level 4 (higher levels write level 4) instead of always
  writing `ruzstd`'s fastest level, and the first CRS lookup takes 13.6 ms instead of 26.6 ms.
  (#1247)
- TIFF and COG writes with LZW compression use a specialized encoder with reusable scratch storage.
  Compressed bytes remain identical to the previous weezl 0.2.1 TIFF encoder, while predictors,
  packed samples, sparse blocks, masks, overviews and the public writer options retain their
  existing behavior. Writer memory admission now includes the encoder's retained witness arrays.
  (#1288)
- Opening a local GeoTIFF now reads about 25 KB instead of 410 KB, and opening a local JPEG 2000
  file about 37 KB instead of 2.1 MB; a JPEG 2000 tile read reads about a third of what it did. The
  readers no longer read the same header bytes again after each seek. (#1101)
- Remote window reads of a COG now fetch all of a window's tiles in one round of requests when they
  fit in the block cache (`TERRIO_HTTP_CACHE_SIZE`), wherever its rows of tiles sit in the file, and
  long runs share the 8 request slots instead of each splitting into 8 pieces. A 512 × 512 px window
  of a 128-band COG on S3 now takes one round of 8–12 requests instead of one round of 8 requests
  per row of tiles: with 128 and 256 px tiles it is now read faster than GDAL (64 px tiles: see
  #1241). (#1241)
- A parallel HTTP range fetch now starts its next request as soon as one is answered with its range,
  instead of waiting until that response's run is stored in order: one slow response no longer holds
  up every request queued behind it. A failure or a whole-file answer still stops new requests at
  once. (#1190)
- `terrio-js/cog`: `openCog` returns as soon as a COG's header has arrived, rather than once the
  whole 64 KiB first block has: over a distant connection an open is about 200–300 ms faster, with
  the same requests and pixels. (#1137)
- `terrio-js` `openUrl`: a remote GeoParquet file opens in one request rather than two or three (110
  ms rather than 318 ms over a 100 ms link), and a GeoTIFF, PMTiles, COPC or FlatGeobuf file opens
  as soon as its header has arrived, rather than once the whole 64 KiB first block has. (#1147)
- In a browser (page or web worker), terrio-js range requests are now sent with `cache: "no-store"`,
  through the default `fetch` or a caller's own. Chrome's HTTP cache lets one request for a URL
  through at a time, so the range requests of one file went out one after another, a round trip
  each, however many terrio-js had in flight. The blocks read still stay in terrio's own cache
  (`cacheSize`); a later page load fetches them again. Node, Deno, Bun and Cloudflare Workers
  requests are unchanged. (#1191)
- terrio-js reads of one remote file (`openUrl`, `openCog`, `openZarr`) awaited together now run
  together: a map asking for 32 tiles of one COG sends their requests at once, within the twelve a
  remote keeps in flight, and a block two reads need is fetched once. A 1600 x 900 Leaflet view of a
  COG behind 150 ms of latency loads in 1.2 s instead of 5.0 s, with the same requests and bytes.
  (#1192)
- terrio-js opens vector files 1.7–4× faster: the WebAssembly memory now grows a quarter at a time
  instead of 64 KiB at a time. Opening 90,000 polygons from bytes takes 195 ms instead of 789 ms
  (FlatGeobuf), 302 ms instead of 1278 ms (GeoPackage) and 959 ms instead of 1624 ms (Shapefile).
  Any read that allocates a lot in wasm gains too. (#1150)
- terrio-js `toGeoJSON()` is about 1.6× faster on polygon layers: each chunk's geometries are made
  in one JavaScript call. For 90,000 polygons it takes 446 ms instead of 707 ms (FlatGeobuf), 472 ms
  instead of 766 ms (GeoPackage) and 441 ms instead of 730 ms (Shapefile). The output is unchanged.
  (#1151)
- `terrio.rio.warp.reproject()` given a band (`rio.band(ds, ...)`) and a destination grid
  (`dst_transform` and a destination array) now reads only the source window that grid covers, as
  GDAL's warper does, instead of reading the whole band first. Outputs are unchanged. Other cases
  read the whole band as before: `sum` resampling, GCP or RPC sources, a source without
  georeferencing, and extra warp options such as `SOURCE_EXTRA` or `SAMPLE_STEPS`. (#1176)
- `terrio.rio.shutil.copy` now copies a source with a dataset mask (internal or `.msk`) to a COG, or
  to a GeoTIFF larger than `TERRIO_RIO_IN_MEMORY_LIMIT`, a row of tiles or a slab at a time, reading
  the mask with the pixels, where it held both until the copy closed; the file is the same.
  `_terrio.CogWriter(..., mask=True)` takes each slab's `(rows, width)` mask in `write(array,
  mask)`. A mask that fails to read now raises `RasterioIOError` in every copy and from
  `dataset_mask` and `read_masks`, as pixels do, where it raised `TerrioIOError`: code catching
  `TerrioIOError` there should catch `OSError`, which both are. A COG written in rows whose tiles
  fail to compress or to be written now refuses every later write and its close, leaving its file
  empty. A masked COG's row write is checked, before it starts, for the most it can allocate at
  once, and the strips an operation writes to a COG are checked as row writes are; such a write is
  refused with `ResourceLimit` when that is more than the memory the process can use. (#1158)
- `terrio.rio.shutil.copy` reads a JPEG 2000 source a whole row of its tiles at a time, so that each
  tile is decoded once, whenever that row's decoded pixels fit in the block cache's size
  (`TERRIO_CACHEMAX`, 64 MiB by default) in the source's type or the copy's, whichever is wider:
  when it writes a COG in rows, a GeoTIFF larger than `TERRIO_RIO_IN_MEMORY_LIMIT`, or a file from
  the pixels it holds. A JPEG 2000 read keeps none of the tiles it decodes, and these copies cut its
  rows of tiles across their reads: a 10980 x 10980 UInt16 image was copied to a COG 512 rows at a
  time over 1024-row tiles. That copy now takes 5.17 s instead of 6.12 s, and 39.5 s of CPU instead
  of 47.2, on 16 CPUs (9.46 s instead of 11.71 on 4), and writes the same file byte for byte. A COG
  copy also hands its writer each tile row as a view of what it read, instead of a copy it kept
  while the row was written. Holding a whole row of tiles while its first rows are written takes
  half a row of tiles more memory than before: on 16 CPUs the copies' peaks are those of `main`
  within the spread of the runs, or lower; on 4 CPUs they are up to 40 MiB higher (see #1168).
  (#1168)
- `terrio.rio.shutil.copy(src, dst, driver="COG")` of a single-band image computes its overviews on
  the thread pool: a row of overview blocks that is a single block is now resampled in two pieces of
  its rows there, while it was resampled on the calling thread, which meanwhile gave the writer no
  rows. On a 10,980 x 4,096 `uint16` image, the copy takes 0.69 s instead of 0.84 s with the same
  processor time (3.60 s against 3.61 s), and the calling thread's share of the overviews falls from
  0.57 s to 0.17 s; the 10,980 x 10,980 `uint16` JPEG 2000 copy takes 5.46 s instead of 5.87 s
  (medians of three runs on 16 CPUs). The file is the same byte for byte, but for the sign of a NaN
  where an addition meets two NaN values of different signs (see #1180); peak memory is the same
  within the spread between runs. (#1180)
- Overviews are computed with fewer instructions again: with one thread, the overview kernels of COG
  writes, `add_overviews` and resampled reads run up to 51% fewer instructions than since #1180
  (`average`), and between 24% fewer and 3% more than before it; `terrio translate --outsize 50% 50%
  -r bilinear` runs 6 to 7% fewer. Every value written is the same. Where an `average` overview of a
  `float32` band adds two NaN values of different signs, the sign of the NaN written can differ from
  #1180's build, as Rust leaves it unspecified. (#1204)
- Run overlapping outside data-parallel calls serially on their calling threads while the lone
  outside caller uses Terrio's worker pool. Calls already on pool workers continue using that pool;
  serial fallback does not enter Rayon's global pool. (#1210)
- A `STACIT:` mosaic of remote items now reads a window's items up to eight at a time instead of one
  after another. A 2048 × 2048 window of eight Sentinel-2 COGs on Earth Search took 31 s and now
  takes 12 s, with the same pixels. Local items are read as before. (#1179)
- A STACIT mosaic window is now built in the mosaic's data type rather than in Float64 and converted
  at the end. A local mosaic window of 4096 × 4096 UInt16 pixels peaks at 211 MB instead of 307 MB.
  Pixels are byte-identical. (#1184)
- A STAC catalog or collection that lists its items as `rel=item` links now fetches those item
  documents sixteen at a time instead of one after another. A STACIT mosaic of a 300-item collection
  served with 50 ms latency opens in 3.2 s instead of 29.0 s, with the same requests and the same
  result. (#1188)
- A local GRIB file opened to be read by window (`terrio.rio.open`, `open_raster(..., lazy=True)`)
  is no longer read into memory: the dataset reads each message's header at open and a band's
  message when the band is read, as a remote GRIB file is read by range (of two kinds of message it
  reads more at open, and keeps none of it: see #1163). The bands it decodes are kept as decoded in
  the process-wide block cache, under `TERRIO_CACHEMAX` (64 MiB by default), instead of up to 256
  MiB of Float64 bands in each open dataset: whole when they fit, otherwise the rows a read needs
  and those nearest them. On Unix, the datasets open at once on one version of a file that has gone
  unchanged for 2 seconds, including the spare readers Python opens to read a raster from several
  threads, share them. GRIB bytes opened from memory are no longer copied. Four datasets of a
  64 MiB file held 256 MiB once opened and 768 MiB after a one-pixel read of each; they now
  hold nothing once opened and 64 MiB after the reads, in the cache. Opening the file and reading a
  first window takes less time than on `main`, with the default cache and with one that holds the
  band. (#1163)
- Opening a GRIB file no longer reads the data of a message's fields, and a remote dataset no longer
  keeps the GRIB1 messages it reads whole to work out their nodata. In a GRIB2 message of several
  fields, each field's sections come after the data of the field before it: to reach them, the open
  read that data (48 of the 64 MiB of a message of four 16 MiB fields), and a remote dataset kept it
  for as long as it was open. The open now skips the bodies of the data, bitmap and local use
  sections by their lengths, on both readers. That message's remote open now fetches 0.02 MiB in 4
  requests, where it fetched 48.00 MiB in 22; its local open reads 0.02 MiB, where it read 48.01
  MiB. A GRIB1 message whose nodata depends on its values is still read whole at open to work out
  its nodata, and is then dropped: eight such messages of 4.2 MiB held 33.7 MiB after a remote open
  and now hold 0.1 MiB, and a read of one of their bands fetches its message again. (#1264)
- GeoParquet spatial filters now skip row groups using native GEOMETRY and GEOGRAPHY bounding-box
  statistics, including files without covering columns. Parquet streaming conversions prune
  attribute predicates with row group min/max statistics, read predicate columns first, and fetch
  payload only from groups containing matching rows. Remote Parquet conversions use this streaming
  path. (#1031)
- GeoParquet files with GeoArrow point geometries read in time linear in the number of rows: a bbox,
  filter or threaded read of 2 million points took over 120 s and now takes about 1 s. GeoArrow
  coordinates and covering bbox columns are read as numbers directly, not through a JSON value per
  number. (#1270)
- GeoParquet files with GeoArrow geometries and no covering bbox column skip the row groups a bbox
  read cannot touch, from the min/max statistics of their `x` and `y` coordinate columns, as GDAL
  does. Sixteen bboxes on a 2-million-point file read 539 MB instead of 1.28 GB, and one bbox over
  HTTP transfers what GDAL does (33 MB instead of 50 MB). (#1281)
- `terrio.pyogrio.read_arrow(path, bbox=...)` and the Arrow export of `terrio.open_stream(path,
  bbox=...)` read a GeoParquet file's row bounding boxes once instead of twice: bbox reads are 35%
  faster on average (geometric mean over 40 cases), up to 8x for 16 bboxes over HTTP. (#1280)
- `terrio.pyogrio.read_arrow` and `terrio.open_stream` read a GeoParquet file whose stored CRS
  terrio identifies as a known code (an EPSG code as PROJJSON, as GeoParquet writers store it)
  without importing pyproj. Before, the stored PROJJSON was validated by pyproj, imported for that
  alone: about 23 ms of a process's first read. (#1290)
- `terrio.sql(path, ...)` and `terrio sql` on a local GeoParquet file now pass a single-layer
  query's WHERE clause to the reader: row groups whose column min/max statistics exclude it are
  skipped, and the other columns are decoded for matching rows only. `id < 4000` on the matrix files
  is 1.5–2.8x faster, and an unsorted file reads 22 MB instead of 83 MB. `IN` lists now prune by
  statistics too. (#1294)
- The Python wheels now install about a third smaller on Linux and macOS: the extension module drops
  from 114 to 76 MB on Linux x86_64 and from 95 to 62 MB on macOS arm64. They are built without
  symbols and with whole-program LTO, through a new `wheel` Cargo profile. The API and behavior are
  unchanged. (#1130)
- Read an alpha band mask through `read_geotiff_samples` for GeoTIFF sources instead of building a
  throwaway `RasterDataset` via `read_window`, and fall back to `read_window` for other formats.
  Pure performance: the mask bytes are unchanged. (#1203)

### Fixes

- An unknown `TERRIO_WARP_GRID` value now reaches Python callers as a `UserWarning` naming the
  variable and the ignored value, instead of being silently dropped. (#1039)
- A new `terrio.rio` dataset now reports the color interpretation its writer gives the bands when
  none is set, the one its file reads back if the file keeps the dataset's number of bands: red,
  green and blue (the fourth band undefined) for a JPEG 2000 dataset of three or four bands, RGB or
  RGBA for PNG and WebP, undefined for the bands of Zarr (but a single one) and GRIB, and
  `photometric` and `alpha` change only GeoTIFF and COG datasets, whose writer takes them. Datasets
  of every other format reported gray, then undefined, so a JPEG 2000 dataset given the color
  interpretation it reported (`dst.colorinterp = dst.colorinterp`, or the last of four bands made
  alpha) was written grayscale with unspecified channels and read back undefined; it is now written
  sRGB, with an opacity channel for the alpha band. A gray first band set on a Zarr dataset of
  several bands is now written gray, not undefined. (#1088)
- A `terrio.rio` GeoTIFF or COG writer larger than `TERRIO_RIO_IN_MEMORY_LIMIT` (512 MiB by default)
  keeps its pixels in a temporary file beside the output, mapped in memory. That file now has no
  name, so a writer killed before `close()` leaves nothing behind, where it left
  `<output>.terrio-<hex>.tmp` at the raster's full size; a nonzero nodata is no longer written to
  all of it when the dataset is opened; and `close()` reads back only the blocks written, making the
  others of nodata (or 0) without touching the file. Writing one 512 x 512 window into a 20,000 x
  20,000 uint16 GeoTIFF peaked at about 850 MiB of RSS and, with nodata 65535, allocated 800 MB of
  temporary file at `open()`; it now peaks at about 128 MiB and allocates 2.6 MB. Dense writes take
  the same time and write the same files, byte for byte. (#1128)
- `terrio.GeoTiffWriter.write` refuses a mask that is not shaped `(rows, width)` for the rows it
  comes with, and a mask given to a writer created without `mask=True`, with `InvalidArgumentError`,
  before it takes the rows, as `CogWriter.write` does since #1158. Before, it flattened the mask and
  the core's GeoTIFF row writer compared only the number of values, so a transposed mask of the same
  size masked other pixels; and the core dropped a mask given for a GeoTIFF without one, which was
  then written without a mask. Neither raised. A closed writer now says that it is closed before it
  looks at the rows and the mask. (#1232)
- GeoTIFF writers now honor `SPARSE_OK=YES` (`sparse_ok=True` in `terrio.rio`), omitting
  full-resolution blocks whose samples are all nodata, or zero without nodata. Omitted blocks have
  zero offsets and byte counts and read back as nodata or zero through whole-file, windowed and
  remote reads. COGs continue to store every tile and warn when sparse output is requested. (#1139)
- A window of a GeoTIFF stored as one compressed strip that decodes to more than the chunk limit
  (256 MiB by default, `TERRIO_TIFF_MAX_CHUNK_BYTES`), and to at most four times it, can now be
  read: the strip is decoded as a stream from its start to the window's last row, the rows before
  the window dropped as they are decoded, instead of being decoded whole and refused with
  `ResourceLimitError`, even for a 1 x 1 window. A nearest-neighbour read smaller than such an image
  (`read_resampled`, `terrio.rio`'s `read(out_shape=...)`) reads the rows it samples the same way,
  the strip once; so does one of an uncompressed strip. On a 16,500 x 16,500 Deflate strip
  (1,090,567 bytes on disk, 272,250,000 decoded), the three reads that raised `ResourceLimitError`
  return the pixels; a window at the end of a 32,768 x 32,768 Deflate strip (1 GiB decoded: the most
  a compressed strip read may declare by default) peaks at 4 to 4.6 MiB of RSS (refused on `main`,
  or about 1 GiB with the limit raised). A compressed strip that declares more is refused at once,
  as before, and so is a read that would decode more by rows in all, summed over the strips and
  bands it reads: that bounds the decoding a read does. Each read decodes such a strip from its
  start to the window's last row: at the default limit, a read of the last pixel of a 1 GiB strip of
  zeros takes 0.2 to 0.4 s, less than a window over four tiles at the limit takes on `main` (0.28 to
  1.8 s, from files as small). For files you do not trust, `TERRIO_MAX_DECLARED_BYTES` bounds what a
  raster may declare. (#1166)
- A window of a GeoTIFF stored as one uncompressed strip larger than the chunk limit (256 MiB by
  default) can now be read: the strip is read by the rows the window needs, at their offsets in the
  file, instead of being refused with `ResourceLimitError`. (#1100)
- GeoTIFF and COG writes with `LERC`, `LERC_DEFLATE` or `LERC_ZSTD` now leave the padding of partial
  right and bottom edge tiles out of the LERC valid-pixel mask when a chunk holds one floating-point
  sample per pixel (one band, or `INTERLEAVE=BAND`), as GDAL does. Terrio encoded that padding as
  valid zeros, so its edge-tile masks were not GDAL's. With `MAX_Z_ERROR` > 0, the zeros also
  entered the statistics of the edge tiles' LERC blocks, so the decoded values there differed from
  GDAL's, each still within `MAX_Z_ERROR` of the source. Lossless pixels are unchanged. Integer and
  pixel-interleaved LERC tiles, and the other compressions, keep GDAL's unmasked zero padding.
  (#1248)
- COG writes now read `PREDICTOR` as GDAL's COG driver does. `YES`, `ON` and `TRUE` select the
  floating-point predictor (3) for Float32 and Float64 data and horizontal differencing (2) for
  integers. `STANDARD` means 2, `FLOATING_POINT` means 3, and `FALSE` and `OFF` mean no predictor.
  Terrio wrote 2 for `YES` whatever the data type, and refused `STANDARD`, `FLOATING_POINT`, `ON`,
  `TRUE`, `FALSE` and `OFF`. GeoTIFF writes are unchanged. (#1256)
- COG row writes without a mask now account for compression and overview working memory before
  accepting a slab, rather than checking only the input rows and their copies. A call whose estimate
  exceeds usable memory returns `ResourceLimit` before taking its rows, and can be retried.
  Compression-job bookkeeping scales with band count for masked and unmasked writes. (#1242)
- `validate_cog` (and `terrio validate-cog`) now reports a striped image or overview larger than 512
  pixels on either side as not tiled, in its default rio-cogeo mode, as rio-cogeo 7.0.3 and later
  and GDAL's validation script do. Since #541 it skipped images larger than 512 on one side only. A
  2100 x 1500 striped GeoTIFF with overviews of 2 and 4 therefore passed its 525 x 375 overview,
  which rio-cogeo 7.0.4 reports as "Overview of index 1 is not tiled". GDAL mode is unchanged.
  (#1250)
- Average (and other non-nearest) external overviews of rasters of several pixel-interleaved bands
  are now computed as GDAL computes them, so `.ovr` levels whose decimation ratio is not an integer
  (such as 2601 × 703 → 1301 × 352) are bit-identical to `gdaladdo -ro`. Before, one overview row at
  each of GDAL's chunk boundaries averaged one source row too many (up to 25 % off), and every
  coarser level inherited the error. New `.ovr` images of several bands are now written
  band-separate (`INTERLEAVE=BAND`), as GDAL writes them. (#1045)
- Terrio builds nearest and average overviews for complex GeoTIFF bands, internally or in an
  external `.ovr`, instead of returning `Unsupported`. Whole refreshes preserve readable complex
  samples and keep predictor metadata consistent with the replacement chunks. (#1236)
- External overviews of a GeoTIFF with a per-dataset `.msk` sidecar now build the mask's overviews
  in `<file>.msk.ovr`, as GDAL does with `gdaladdo -ro`, and the `.ovr` levels read those as their
  masks: both GDAL and terrio now see the overview's validity instead of treating it as all valid.
  Terrio also reads the `.msk.ovr` of pyramids GDAL built. (#1259)
- Terrio can build external `.flt.ovr` overviews beside read-only EHdr rasters and read overview
  windows from sidecars created by either Terrio or GDAL. Overview masks are exposed at their stored
  levels, including `.ovr.msk` sidecars. Cancelling a rebuild preserves the existing sidecar byte
  for byte. (#1228)
- In the chunk-dependent sampling (`grid_invariant=False`, or `TERRIO_WARP_GRID=GDAL`) with the 3.12
  kernel scales (the default of `TERRIO_GDAL_COMPAT`), a chunk of a geographic source covering one
  turn of longitude, periodic as it is by default, whose sampled points cross the 180° meridian
  takes its kernel scale from the arc of source columns those points span across the meridian. It
  took it from the distance between their least and greatest columns, which runs the long way round:
  in #1086's two UPS North windows that mirror each other across the meridian, a column of ones
  beside it reached 15 destination columns of the west window, with a largest weight of 0.171, and 4
  of the east one (0.785). It now reaches 4 of each (0.785), and 4 of each of the two windows
  reaching 1 km across the meridian, which both got the wider kernel. With
  `periodic_longitude=False` (#1099) the source's stored edges are a regional source's, and such a
  chunk keeps the scale of the stored columns between them, as before. (#1141)
- Regional geographic warps using GDAL 3.12 chunk-dependent kernel scales now keep matching kernel
  widths across the 180-degree meridian. Whole-turn footprints retain their continuous source span
  when endpoint sampling collapses their circular arc, so coarse one-column windows do not get a
  zero-width kernel. (#1239)
- `terrio warp` and `terrio convert --t-srs` now keep the source's color table in their output, as
  `gdalwarp` does. Before this, a paletted raster such as ESA WorldCover came out as plain gray.
  (#1194)
- A `STACIT:` mosaic read at a reduced size (`translate --outsize`, previews, `read_resampled`) now
  reads each item from its overviews, as GDAL's STACIT driver does. It used to decode every item at
  full resolution and sample the result. The pixels now match GDAL's: a whole Sentinel-2 tile at 60
  m differed from GDAL at 99.4% of its pixels and is now identical. The same read is 35× faster
  (13.8 s → 0.39 s; GDAL takes 1.3 s). (#1182)
- A STACIT mosaic of more items than the process may open files now reads instead of failing with
  "Too many open files". It keeps at most a quarter of the open-file limit (the soft limit of
  `/proc/self/limits`) of its items' files open (an item may hold a second descriptor, its `.msk`
  sidecar), and closes the most recently read one beyond that. Under the default limits (1024 on
  Linux, 256 on macOS) a mosaic of up to 256 items reads as before on Linux; elsewhere (no `/proc`)
  the bound is 64. (#1186)
- A spatial filter given with its corners swapped (`(10, 10, 0, 0)` for `(0, 0, 10, 10)`) now reads
  the features of the rectangle its corners span, in every vector reader that searches by bounding
  box, as the spatial filter applied after the read already took it: GeoParquet (stream, sparse and
  Arrow readers), FlatGeobuf (index search, whole and streamed), GeoPackage (R-tree and per-feature
  checks) and PMTiles/MBTiles vector tiles. Before, these readers compared rows, index nodes or tile
  ranges against the corners as given and returned few or no features. It applies to `open_vector`,
  streams, Python and terrio-js's `openUrl(...).read({ bbox })`. A PROJJSON EPSG code above
  `u32::MAX` in a GeoParquet `crs` now gives no code instead of wrapping to another one (2^32 + 4326
  read as 4326). (#1240)
- `ZonalCube::write_zarr` (and a `.zarr` output of `terrio zonal`) now gives a zone field named
  `zarr.json` (any case), `..` or starting with `__` an array name of its own instead of failing or
  breaking the store, and writes an integer field with nulls as int64 with the fill value `i64::MIN`
  instead of float64 with NaN, so values beyond 2^53 are no longer rounded. (#1149)
- Opening a Golden Software Surfer 6 binary grid (`DSBB`) whose header declares a negative or zero
  column or row count now fails with an error, as GDAL's GSBG driver refuses it. It panicked with
  "capacity overflow" before: the reader read the header's signed 16-bit sizes as unsigned. (#1174)
- On x86-64 and AArch64 CPUs without the features `rustls-graviola` needs, HTTPS requests now fail
  with an error naming the missing features instead of panicking at the first handshake. That covers
  x86-64 CPUs without AVX2, ADX or BMI2: Intel before Haswell or Broadwell, AMD before Zen, many
  Atom, Celeron and Pentium parts, and virtual machines that hide those flags. Plain HTTP keeps
  working on those CPUs. A new opt-in `ring-fallback` feature uses `ring` on such CPUs instead. It
  needs a C compiler, so it is off by default and the default builds stay free of C. Supported CPUs
  keep `rustls-graviola`, as before. (#1255)
- terrio-js: a streamed open (`openCog` from a URL) that fails while its first block arrives now
  counts its request and the bytes it received in the fetcher's `stats()`, as the background path
  already did. (#1155)
- `terrio.rio.CRS.to_epsg()` of a compound reference
  (`urn:ogc:def:crs,crs:EPSG::2154,crs:EPSG::5720`, `EPSG:2154+5720`) now gives the compound CRS's
  EPSG code, as PROJ 9.9.0 and rasterio identify it and as `Layer.crs` reports for the same
  reference: 5698 and 9707 for the first two cases reported. It returned `None`. (#1160)
- `terrio.pyogrio.read_dataframe(..., fid_as_index=True)` (and raw reads with `return_fids=True`)
  now give a GeoPackage row whose ID is `-1` the FID `-1`, as pyogrio does, instead of failing with
  `OverflowError: Python int too large to convert to C long`. (#1291)
- NetCDF and HDF5 reader updates can now ship independently of HEC-RAS engine releases. Terrio's
  direct `netcdf-reader` and `hdf5-reader` move together to 0.13.0, while `ras-commander-fast-hdf`
  0.5.0 retains its own pinned 0.12.1 reader. HEC-RAS stays enabled by default. (#1114)

### CRS engine (terrio-crs 0.3.0)

- `terrio-crs` 0.3.0 adds `Transformer::has_non_ballpark_operation`, `SpatialRef::to_proj4_gdal`,
  `helmert_to_wgs84` and the list of grids a point's transformation needs, moves to EPSG v13.102
  (PROJ 9.9.0), computes `isea` as PROJ 9.9.0 does and the Transverse Mercator Zoned Grid System,
  and reads WKT through one CRS model, fixing many readings to match PROJ 9.9.0.
- terrio-crs now carries the EPSG dataset v13.102 (PROJ 9.9.0's database, 2026-08-27) instead of
  v12.029: 281 more EPSG CRSs, such as SIRGAS-Chile 2025 / UTM zone 19S (EPSG:11476,
  opengeos/RustGIS#2335), with the transformations PROJ 9.9.0 uses. `EPSG_VERSION` is `v13.102`. The
  ESRI table moves from PROJ 9.7.1 to 9.9.0. CI checks every EPSG CRS's transformations against GDAL
  3.13.3 / PROJ 9.9.0 reference points. The raster and vector comparisons stay on GDAL 3.12.2 / PROJ
  9.8.1. (#1077)
- terrio-crs: a deprecated EPSG code now keeps its own definition, as PROJ gives it
  (`CRS.from_epsg`), instead of its replacement's, which GDAL substitutes by default
  (`OSR_USE_NON_DEPRECATED=YES`). GDAL's behaviour is available as
  `SpatialRef::from_epsg_non_deprecated`, alongside `SpatialRef::is_deprecated` and
  `epsg_replacements`, and `list_crs` entries gain `replaced_by` in the CLI, Python and JavaScript.
  Item 9 of #1012. (#1040)
- terrio-crs reads a WKT by its own nodes, as PROJ 9.8.1 reads it, not by a root `AUTHORITY` or `ID`
  that is not its CRS; the declared code is kept only when the WKT's content is that CRS. Before,
  the code replaced the content: British National Grid declaring the geographic EPSG:4277 was read
  as geographic, a valid WKT declaring a code that does not exist (EPSG:1) could not be used, and a
  2D CRS in degrees declaring the compound EPSG:7400 was read in grads with latitude first.
  South-orientated Transverse Mercator now subtracts its false easting and northing (EPSG method
  9808); terrio was 4.5 km off. (#1051)
- terrio-crs reads PROJ strings as PROJ 9.8.1 reads them. Angles use PROJ's spellings (`40D30'N`,
  `40°30'`, `0.7rW`), and text after an angle is refused (`9d-30`). Ellipsoid, datum and unit names
  PROJ does not know (`+ellps=foo`, `+units=feet`) are refused; before, they were read as WGS 84 or
  metres. Origin parameters (`+lat_0`, `+lon_0`, `+x_0`, `+y_0`) that cannot be read are refused for
  the methods PROJ uses them for; before, they were read as 0 (`+lat_0=40D30'N` put a point 4,500 km
  away). (#1062)
- The ellipsoid of a CRS given by a PROJ string is now read as PROJ 9.8.1 reads it. A named
  ellipsoid or datum keeps its shape under `+f`, `+es` and `+e`: `+proj=laea +lat_0=45 +lon_0=-100
  +ellps=WGS84 +f=0` is on WGS 84, where terrio used a sphere, about 4 km off. Under `+a`, it keeps
  its flattening: `+datum=WGS84 +a=6400000` is no longer a sphere, also about 4 km off. An ellipsoid
  PROJ defines by its semi-minor axis (`+ellps=clrk66`, `+ellps=sphere`) keeps that axis; a datum's
  ellipsoid, NAD27's Clarke 1866 too, is defined by its inverse flattening (`+datum=NAD27 +rf=300`
  has b = 6356945.712). Only the first of `+rf`, `+f`, `+es`, `+e` and `+b` counts, where terrio
  took `+b` first. Ellipsoid parameters beside `+datum` drop the datum: `+datum=NAD27 +rf=300` no
  longer gets NAD27's transformation, about 33 m. `+R_V`, `+R_a`, `+R_g`, `+R_h`, `+R_lat_a` and
  `+R_lat_g` now make spheres; terrio ignored them. A shape parameter without a size (`+proj=merc
  +rf=300`) is refused, as PROJ refuses it. (#1026)
- A WKT 1 or WKT 2 prime meridian that PROJ 9.8.1 knows by name (Paris RGS, Ferro, Lisbon and ten
  others; not Copenhagen) is now read in degrees when its value is given in degrees or in EPSG's
  sexagesimal degrees, whatever its unit, as PROJ reads it. A WKT 2
  `PRIMEM["Ferro",-17.4,ANGLEUNIT["degree",...]]` was read 0.27° off before. A WKT 2 prime meridian
  without its own unit is now in its CRS's or base CRS's unit when PROJ takes that unit for an angle
  (an `ANGLEUNIT`, or a `UNIT` named `degree` or `grad`), else in degrees, and never in its axes'
  unit. ATF (Paris) / Nord de Guerre (EPSG:27500), as GDAL and ESRI write it, has its Paris RGS
  meridian in degrees beside grads. terrio read it in grads, 17 km off. ESRI's WKT of ATF (Paris)
  (EPSG:4901) and of Nord de Guerre is now identified as its code, where it had none, 17.8 km off.
  ESRI's Krovak `XY_Plane_Rotation` is now read in the CRS's angular unit: Krovak East North in
  grads (100 grads) is east-north. Before, it was south-west, with its axes swapped and negated, and
  was identified as EPSG:5513. A prime meridian within 1e-10 radians of one of PROJ's named
  meridians is now that meridian, as PROJ's transformations between CRSs use it. NTF (Paris)'s
  2.33722917° is `+pm=paris` (2.337229166667°), where terrio was 0.25 mm off PROJ for every NTF
  (Paris) CRS. (#1024)
- A WKT 1 projected CRS with ESRI's `Mercator_Variant_A` method, or with EPSG's name `Mercator
  (variant A)`, is now read as Mercator (1SP), as PROJ 9.8.1 reads it. Before, terrio refused both.
  One such CRS is EPSG Guidance Note 7-2's example, Makassar / NEIEZ (EPSG:3002), as an ESRI `.prj`
  writes it. It now places 3°S 120°E at the guidance note's E = 5 009 726.58 m, N = 569 150.82 m, is
  identified as EPSG:3002, and goes to WGS 84 by Makassar's transformation, as in PROJ. WKT with a
  node whose keyword has characters other than letters, digits and `_` (`rustgis:unapplied["..."]`,
  `a-b["..."]`, `a"b c"["..."]`) is now read past that node, as PROJ and GDAL read it. Before,
  terrio refused the whole WKT. This holds for WKT 1 and WKT 2 alike. (#1023)
- terrio-crs reads a WKT 1 whose parameters have EPSG's names, as PROJ 9.8.1 does: Albers and
  Equidistant Conic keep their "Latitude/Longitude of false origin" (the Albers false origin was 800
  km off), Polar Stereographic variant B its "Latitude of standard parallel", and Hotine variant B
  its projection centre and "Angle from Rectified to Skew Grid". A `PROJCS` with two `UNIT` nodes is
  in the first, and GeoTIFF GeoKeys projection parameters are read as libgeotiff reads them. (#1059)
- A WKT 2 `BOUNDCRS` with a Helmert transformation to a CRS other than WGS 84 (ED50, OSGB36) now
  places points as PROJ 9.8.1 does. Before, its transformation was dropped, and a bound CRS from
  Bessel to ED50 was about 208 m off. It is now that shift, followed by each of the target CRS's own
  transformations to WGS 84, as PROJ concatenates them. Into a CRS on the target's datum, the shift
  alone is applied, as PROJ applies it. A scale difference given as a ratio in unity (`1.0000067`,
  as PROJ writes it) is now read as a ratio, where terrio read it as parts per million, about 10 km
  off. A bound shift over a source CRS terrio identifies as an EPSG code now wins over the code's
  own transformations, as in PROJ: about 6 m for OSGB36 with its EPSG:4277 id. (#1022)
- terrio-crs: a WKT 2 `BOUNDCRS` now places points as PROJ 9.8.1 does in three cases where terrio
  was wrong: a source CRS that is a WKT 1 `GEOGCS` or `PROJCS`, as GDAL writes one, is read (it was
  refused), with the bound transformation replacing the source's own `TOWGS84`; a Helmert
  transformation by any of the 25 methods PROJ applies is applied (terrio dropped the shift of all
  but three, about 140 m off for a time-dependent coordinate frame transformation); and geocentric
  translations given rotations apply only the translations, as PROJ does (terrio was about 12 m
  off). A time-specific Helmert transformation and a `BOUNDCRS` without its transformation are
  refused, as PROJ refuses them. (#1049)
- A WKT 2 `BOUNDCRS` whose target is a WKT 1 `GEOGCS` with its own `TOWGS84` is again placed by a
  ballpark, as PROJ 9.8.1 places it. Since #1060, a Bessel source bound to an ED50 target
  (`European_Datum_1950`) was given ED50's transformation on Bessel, about 100 m from PROJ. Esri's
  `Mercator_Auxiliary_Sphere` on a datum found by its name, on an altered ellipsoid, now keeps the
  datum's transformation, as in PROJ. (#1061)
- A geographic CRS that names a datum PROJ finds by its name, on another ellipsoid than the datum's,
  now keeps the datum's transformation, run on the file's own ellipsoid, as PROJ 9.8.1 does. Esri's
  Monte_Mario_Italy_1 on an International 1924 ellipsoid of another axis was placed by a ballpark,
  about 80 m from PROJ; it now goes through "Monte Mario to WGS 84 (4)" as in PROJ. A datum named
  with spaces (its official name or an EPSG alias, as PROJ's own WKT writes them) is still placed by
  a ballpark, as PROJ places it. (#1060)
- ESRI's `GCS_Monte_Mario_Rome` (EPSG:4806) now goes through Monte Mario, 72 m from before. (#1029)
- `Transformer::operation_at` now reports EPSG's null transformations (such as "SWEREF99 to WGS 84
  (1)" and "ETRS89 to WGS 84 (1)") and their concatenations by name, with their accuracy, as PROJ
  9.8.1 does. Before, they were reported as "Ballpark geographic offset". A CRS that PROJ doesn't
  resolve to its EPSG code, such as ESRI's ONGD14 WKT, is now placed through PROJ's datum pivot, as
  PROJ places it. (#1063)
- An Esri or WKT 1 geographic CRS can name an EPSG datum but sit on another ellipsoid than the
  datum's. If the datum's transformation to WGS 84 is a null transformation ("TWD97 to WGS 84 (1)",
  RDN2008, IGM95, MAGNA-SIRGAS), terrio now applies it geocentrically, from the WKT's ellipsoid to
  WGS 84's, as PROJ 9.8.1 does. Before, it returned the point unchanged, up to 70 m from PROJ (TWD97
  on International 1924). (#1064)
- `SpatialRef::geographic_code()` gives GR96, EPSG:4747, for ESRI's `GCS_Greenland_1996` (on
  `D_Greenland_1996`) and the projected CRSs on it, as PROJ 9.8.1 identifies it by name. The CRS
  itself keeps no code and its own datum's ballpark to WGS 84, as PROJ places it. (#1065)
- A CRS that carries its own datum shift (a WKT's `TOWGS84` or a `BOUNDCRS` to WGS 84, a PROJ
  string's `+towgs84`) is now written to GeoTIFF GeoKeys with GeogTOWGS84GeoKey. It is never written
  as a code it is only identified as. Before, ESRI's British_National_Grid with
  `TOWGS84[375,-111,431,0,0,0,0]` (identified as EPSG:27700, as GDAL identifies it) was written as
  ProjectedCSTypeGeoKey 27700 alone, so it read back 3.1 m from where the WKT places it (#1012 item
  62, reported by RustGIS). (#1069)
- A Web Mercator WKT with its own `TOWGS84` (ESRI's WGS_1984_Web_Mercator_Auxiliary_Sphere with
  `TOWGS84[0,0,0,0,0,0,0]`, zero or not) is now placed as EPSG:3857, as PROJ 9.8.1 places it.
  Before, terrio identified it as 3857 and then applied the shift through geocentric coordinates on
  the projection's sphere, which put 45°N 30.2 km and 60°N 37.1 km north of PROJ, with an inexact
  inverse (#1012 item 63, reported by RustGIS). (#1070)
- A GeoTIFF that terrio writes for a CRS with a datum shift of its own, and with an EPSG code its
  WKT declares, now reads back with that shift. Before, it was read as the bare code and placed by
  the code's own transformations: up to several metres away, where the shift differs from them.
  (#1126)
- A CRS identified as an EPSG code but carrying its own `TOWGS84` (a WKT, or GeoKeys with
  GeogTOWGS84GeoKey beside the code) now transforms into a CRS on the code's own datum with no datum
  shift, as PROJ does. A LAS file in NAD83 / UTM zone 16N with `TOWGS84[0,0,0]` reprojected to NAD83
  (EPSG:4269) is the inverse projection alone again, not a route through WGS 84 that could pick up a
  grid and move points 0.2 m. (#1187)
- terrio-crs: a WKT 1 with `TOWGS84` and no EPSG code now goes into a CRS on its own datum without
  the shift, as PROJ does. A custom Transverse Mercator on NAD83 with `TOWGS84[100,0,0,0,0,0,0]`
  goes into EPSG:4269 by the inverse projection alone, where it used to go through WGS 84 with the
  shift. A WKT 1 on a datum whose name resolves to none keeps the shift. (#1195)
- terrio-crs can now say which datum shift grids a point's transformation needs, missing ones
  included, with where to get them: `Transformer::best_operation_grids_at(x, y, z)` returns each
  grid's name on the PROJ CDN, its URL, whether the URL gives the file and whether the grid has an
  open licence (from PROJ's database, as PROJ's `proj_coordoperation_get_grid_used` reports them),
  and whether terrio finds it now. `default_grid_search_paths()` gives the directories grids are
  looked up in by default. A PROJ string naming a grid by its name before PROJ 7 (`+nadgrids=conus`)
  now finds it under its current name (`us_noaa_conus.tif`), as PROJ does, and the `ONLY_BEST=YES`
  error for a missing grid names it. (#1075)
- terrio-crs gains `SpatialRef::to_proj4_gdal()`, the PROJ string GDAL writes for a CRS
  (`OSRExportToProj4`, GDAL 3.13.3 on PROJ 9.9.0). It is `to_proj4()` without `+type=crs`. For an
  EPSG or ESRI code's own definition it also adds what GDAL adds: the `+towgs84` of the CRS bound to
  WGS 84 and, for a compound CRS, the geoid model (`+geoidgrids=… +geoid_crs=…`). RustGIS asked for
  it so that its `.prj`/PROJ exports keep GDAL's datum shift. (#1098)
- terrio-crs gets `helmert_to_wgs84(code)`, the datum shift to WGS 84 of an EPSG geographic CRS, as
  `+towgs84` carries it. For a projected or compound CRS, it is that of the base geographic CRS. The
  shift is the first transformation that needs no grid in PROJ 9.9.0's order, when PROJ runs it as a
  single 3- or 7-parameter Helmert transformation: metres, arc-seconds in the position vector
  convention, and ppm. (#1105)
- terrio-crs now carries ESRI:102151 (Tokyo_UTM_Zone_51N, deprecated) and ESRI:102964
  (GGRS87_TM87_(Kastellorizo)). Until now, `SpatialRef::from_esri`, `list-crs` and `to_proj4_gdal`
  didn't know them, although PROJ 9.9.0 and GDAL 3.13.3 do. (#1106)
- New: `Transformer::has_non_ballpark_operation()` tells whether any transformation but PROJ's
  ballpark links two CRSs, within the two CRSs' extents, as PROJ 9.9.0's candidate operations
  (`proj_create_operations`) do. So a caller can say that a datum has no transformation to WGS 84
  without sampling `operation_at` at many points. It is false when only the ballpark links them (a
  datum known by its ellipsoid alone, or EPSG:8987 SIRGAS-CON SIR17P01, whose only transformation
  needs a grid the PROJ CDN does not serve). It is true between CRSs of one datum. Requested by
  RustGIS; refs #1012 (item 15). (#1244)
- terrio-crs now computes the Transverse Mercator Zoned Grid System (EPSG method 9824), ported from
  PROJ 9.9.0's `tmerczoned`. EPSG v13's WGS 84 / UTM grid system (EPSG:32600 northern, 32700
  southern), which `from_epsg` refused since #1077, now resolves, transforms and is listed. Its
  points match GDAL 3.13.3 / PROJ 9.9.0 within 1 cm, as every other EPSG CRS's do. (#1096)
- `+proj=isea` is now computed as PROJ 9.9.0 computes it: PROJ's new polyhedral Snyder equal-area
  projection, ported in `crates/terrio-crs/src/projections/polyhedral.rs`. It replaces terrio's port
  of PROJ 9.8.1's `isea.cpp`, and its results match GDAL 3.13.3 / PROJ 9.9.0 within 40 nm forward,
  with the inverse defined at every point. (#1097)
- A WKT's own EPSG code is now recognised wherever its root `ID` or `AUTHORITY` stands, as PROJ
  9.9.0 reads it: before a `REMARK` (as in PROJ's own WKT 2 of EPSG:4073 or 6986) or `AXIS` nodes,
  with a `URI` or `CITATION` of its own, or in a WKT written with `(`/`)` brackets. Such a WKT on a
  datum terrio cannot identify by content (WGS 84 on PROJ's placeholder datum `unknown`) now gets
  its code, and a GeoTIFF of EPSG:6986 written by terrio reads back as EPSG:6986. Of several root
  identifiers, the one PROJ's `to_epsg()` takes counts. (#1112)
- terrio-crs reads the rest of a WKT as PROJ 9.9.0 does where it read part of it. A WKT 2 ellipsoid
  is in its `LENGTHUNIT`: `metres_per_unit` and `semi_major_axis` of PROJ's WKT 2 of EPSG:4157
  (Clarke 1858 in Clarke's feet) were 3.28 times PROJ's. ESRI's `VERTCS` is a vertical CRS, with
  `PARAMETER["Direction",-1]` an axis down, and ESRI's `GEOGCS[…],VERTCS[…]` (its WKT of EPSG:9707)
  a compound CRS; terrio read the latter as a 2D WGS 84. A vertical CRS without a code is identified
  by its name, datum, unit and direction, as PROJ identifies it (ESRI's `EGM96_height` is
  EPSG:5773). `has_north_east_axis_order` of a `BOUNDCRS` goes by its source CRS, as `axis_order`
  does. Of two datum, ellipsoid or base CRS nodes, the first in the WKT's order counts, whatever its
  keyword (terrio had a fixed keyword order, about 100 m off on British National Grid). #1058 step
  1b, the rest after #1112; #1012 items 58, 59 and 60. (#1113)
- terrio-crs reads GDAL's `PROJ4_GRIDS` extension of a vertical CRS where PROJ 9.9.0 does. In the
  vertical datum, where GDAL writes it, it makes the CRS its grids, of no EPSG code, even with a
  declared `AUTHORITY` (PROJ reads a bound CRS of no code); terrio kept the declared code and its
  geoid models and dropped the grids, while its PROJ string wrote them. It also wins over one at the
  root. One at the root, which PROJ ignores, is ignored beside a declared code of the CRS's unit and
  direction, and read as before otherwise. The PROJ string writer takes the same grids instead of
  the first `PROJ4_GRIDS` in the text. Follow-up to #1113 (#1058 step 1b). (#1115)
- terrio-crs reads a WKT's ellipsoid and datum where PROJ 9.9.0 reads them, not as the first one
  found anywhere in the text. A bound CRS written with its target first now has its source's
  ellipsoid and datum, as in PROJ, where it had its target's. Nothing else changes; the registry
  corpus gives the same results. (#1124)
- terrio-crs writes a southern UTM zone's conversion with its EPSG code, 16100 + zone (EPSG:16133
  for UTM zone 33S), in both PROJJSON forms. Before, it wrote 17000 + zone: 17033, which no
  conversion in the EPSG dataset has, or another conversion's (zone 1S's 17001 is "TM 1 NW"). And
  `SpatialRef::to_projjson` no longer writes a conversion code inside a CRS that has its own
  (EPSG:32633's or EPSG:32733's), as PROJ 9.9.0 writes them. (#1132)
- `SpatialRef::to_projjson` writes a PROJ string's projection as PROJ 9.9.0 does in four more cases.
  Two of them placed coordinates wrongly when the PROJJSON was read back. An oblique Mercator given
  by `+lon_0` without `+lonc` was written centred on `lon_0`, and was placed about 13,000 km away.
  PROJ and terrio both ignore `lon_0` there and centre it on 0°. Mercator with `+lat_ts=0` and a
  `+k` was written as variant A with that scale, 1 % off. PROJ and terrio both ignore `k` when
  `lat_ts` is given. (#1134)
- The WKT 1 writer writes LCC with a second standard parallel given as
  `Lambert_Conformal_Conic_2SP`, as PROJ 9.9.0 does, also when it equals the first and the latitude
  of origin. Before, `+lat_0=45 +lat_1=45 +lat_2=45` was written as 1SP. The two describe the same
  projection, so no coordinates move. And `describe()`, which the GeoKeys writer uses, takes
  south-orientated Transverse Mercator for the same axes as the WKT 1 writer: `+axis=wsd` as well as
  `wsu`. (#1135)
- A WKT 1 with GDAL's `Mercator_1SP` and a `latitude_of_origin` other than 0 is now read as Mercator
  with that latitude as its standard parallel (`+lat_ts`), as PROJ 9.9.0 and GDAL read it (GDAL
  #3026). Before, terrio ignored the latitude and placed points hundreds of kilometres away. With
  latitude 30° and central meridian 10° on WGS 84, (12°, 40°) is (192972.56, 4193749.94) in PROJ,
  and was (222639, 4838471) in terrio, 645 km away. (#1142)
- A WKT 1 with GDAL's `Lambert_Conformal_Conic_2SP`, or `Lambert_Conformal_Conic_2SP_Belgium`, and a
  `scale_factor` is now read without that scale, as PROJ 9.9.0 reads it. These 2SP methods have no
  scale parameter. Before, terrio applied the scale and placed points kilometres away: 0.99 on NAD27
  at (-96°, 40°) is about 19 km off in northing. ESRI's `Lambert_Conformal_Conic` keeps applying its
  `Scale_Factor`, as PROJ does (2SP Michigan). (#1144)
- An ESRI WKT 1 with `Lambert_Conformal_Conic`, one `Standard_Parallel_1` and a different
  `Latitude_Of_Origin` is now read as PROJ 9.9.0 and GDAL read it: LCC 1SP at the latitude of origin
  (`+lat_1 = +lat_0 = Latitude_Of_Origin`), with its `Scale_Factor`. Before, terrio took
  `Standard_Parallel_1` as the cone's parallel. That placed points hundreds of metres from PROJ's:
  about 300 m for a parallel of 42° against an origin of 40°. (#1146)
- Hotine Oblique Mercator variant A with an azimuth and a rectified grid angle of 90° is now read as
  the Swiss oblique Mercator (`+proj=somerc`), as PROJ 9.9.0 and GDAL 3.13.3 read it. This covers
  WKT 1's `Hotine_Oblique_Mercator` and ESRI's `Hotine_Oblique_Mercator_Azimuth_Natural_Origin`,
  where a missing grid angle counts as the azimuth, WKT 2's EPSG method 9812, and GeoTIFF's
  ProjCoordTransGeoKey 3. terrio already read variant B at 90°/90° that way. Variant A was read as
  `+proj=omerc +no_uoff`, which places points thousands of kilometres from PROJ: centre (10°, 40°),
  point (11°, 41°), y = 111521.96 in PROJ against 10097004.54 in terrio. (#1148)
- terrio-crs now reads a WKT 2 projected CRS whose CS has an axis along neither east-west nor
  north-south (`south, up`, `west, up`, `northNorthEast, eastSouthEast`), or one direction twice,
  east then north, as PROJ 9.9.0 reads it. terrio read `south, up` as `+axis=esu`, which put 18.5°E
  33.9°S on Transverse Mercator at y = 3,752,682 instead of PROJ's −3,752,682, about 7,500 km apart.
  Part of #1012 item 31 (#1058 step 5c). (#1152)
- terrio-crs now reads Krovak's axes in WKT 1 as PROJ 9.9.0 does. In ESRI's dialect without ESRI's
  east-north scale and rotation of the plane, they are south-west whatever the `AXIS` nodes say;
  west-south is the one exception. PROJ guesses that dialect from a `GEOGCS` named `GCS_…` or a
  `DATUM` named `D_…`. In every other case the `AXIS` nodes decide, also when ESRI's plane
  parameters are present. 57 of the 120 combinations recorded from PROJ put a point elsewhere in
  terrio before, by up to about 2,500 km. An ESRI `.prj` without `AXIS`, the usual case, was already
  right and is unchanged. Part of #1012 item 31 (#1058 step 5c). (#1153)
- terrio-crs's WKT 1 of a Krovak PROJ string now writes the pseudo standard parallel as 78.5, as
  PROJ 9.9.0 writes it, whatever `+lat_ts` says. terrio wrote the `+lat_ts` value instead:
  `+lat_ts=78` gave `pseudo_standard_parallel_1` 78, a WKT 1 that PROJ cannot transform. PROJ and
  terrio both compute Krovak on 78.5 and ignore `+lat_ts`, so the value written described a
  projection neither applies. terrio's PROJJSON already wrote 78.5. Part of #1012 item 31 (#1058
  step 5c); this was the item's "cause not found" part. (#1156)
- terrio-crs's WKT 2 reader now reads five more EPSG methods, as PROJ 9.9.0 reads them. Before, a
  CRS of one of them was read only through its `ID`. Without one, it was refused: in a `BOUNDCRS`'s
  source, or in WKT 2 written by tools that drop the code. (#1159)
- terrio-crs's PROJJSON writer now writes four more projection methods, as PROJ 9.9.0 writes them:
  Hyperbolic Cassini-Soldner (EPSG method 9833), Guam Projection (9831), Krovak Modified and its
  north-orientated form (1042, 1043), and Colombia Urban (1052). terrio has read and computed these
  since #1159, but `to_projjson` refused them ("no PROJJSON for the parameter +hyperbolic", "for the
  projection +proj=col_urban"). Their EPSG CRSs (3139, 3993, 5224, 5225, 5515, 5516, and the
  Colombia Urban CRSs 6244 to 6275) now have a PROJJSON. Follows #1012 item 43 (#1058 step 5c),
  whose note named this writer gap. (#1169)
- terrio-crs's `to_gdal_projjson(false)` (the PROJJSON GDAL writes for a CRS read from its WKT,
  behind terrio.rio's `CRS.to_dict(projjson=True)`) now reads WKT 1 projection parameters under
  their EPSG names too, as PROJ 9.9.0 and terrio's own WKT 1 reader do. It read only GDAL's names,
  and wrote the default for any other: an Albers WKT 1 with `Latitude of false origin` 40 was
  written with 0. A `Polar_Stereographic` with no latitude of origin, which `from_wkt` refuses, is
  refused too, where it was written as variant B. #1012 item 52 (#1058 step 5). (#1170)
- Six kinds of unusual WKT now give the PROJ string PROJ 9.9.0 gives them: an ellipsoid in its own
  unit (`+a=6378137.001384`, not 20925646.33 feet taken as metres), a prime meridian in its own unit
  (`+pm=9` for 10 grads, not 10°), WKT 2's long `PRIMEMERIDIAN` keyword (`+pm=2`, not Greenwich), a
  parameter in a time unit or in a length and then an angle unit, and a rotated pole's CS unit after
  its axes. terrio-crs now builds a WKT CRS's PROJ string from its CRS model. (#1211)
- `wkt_proj` and the method lookup of a WKT definition take their PROJ string from the CRS model
  too, so they agree with the definition as PROJ 9.9.0 reads the text: the unusual WKT of #1211, a
  `PROJCRS` with a WKT 1 `GEOGCS` before its `BASEGEOGCRS` (on the first), and a `CONVERSION` with
  WKT 1's `PROJECTION` for its `METHOD` (now read; it was refused). (#1214)
- `SpatialRef::to_proj4` of a PROJ string with `+datum=NAD27` and another semi-major axis now keeps
  the datum's flattening, as PROJ 9.9.0 writes it. `+proj=longlat +datum=NAD27 +a=6378000` was
  written `+a=6378000 +b=6356583.8`, with Clarke 1866's semi-minor axis, an ellipsoid with a
  semi-minor axis 206 m off. It is now `+a=6378000 +rf=294.978698213898`, which is PROJ's string.
  Reading was right and stays as it was. #1012 item 38. (#1231)
- `SpatialRef::to_proj4` now writes numbers as PROJ 9.9.0 does: a value within 1e-8 of a tenth is
  written as that tenth, and a value whose 15 significant digits hold ten nines in a row is written
  with 14. A WKT 2 `BOUNDCRS`'s scale difference given as a ratio (1.000007) was written
  `+towgs84=…,7.00000000009027` and is now `7`, as PROJ writes it. Likewise `+lat_0=45.000000001
  +lon_0=9.29999999999 +k=0.99999999999` is written `+lat_0=45 +lon_0=9.3 +k=1`. Only the written
  string changes: terrio reads, identifies and transforms every CRS as before. Refs #1012 (item 45,
  with the readings below kept). (#1233)
- A WKT 2 `BOUNDCRS` to another CRS than WGS 84 now places points outside that CRS's transformations
  as PROJ 9.9.0 does: by the bound shift and the CRS's ballpark (no further shift), not by one of
  its transformations far from its area. A Bessel `BOUNDCRS` to DHDN moves (14.1°, 47.8°) to
  (14.098264, 47.798542) in WGS 84, as PROJ, where terrio was 161 m away (716 m at (-100°, 40°);
  CH1903 211 m, Tokyo 922 m, NTF 17 m). Into a CRS whose area none of the other CRS's
  transformations reaches, PROJ applies no shift at all, and so does terrio now (a bound CRS to
  OSGB36, into UTM zone 33N, was 217 m away). Refs #1012 (item 22). (#1237)
- A CRS bound to a hub CRS (a PROJ string with `+towgs84`, or a WKT 2 `BOUNDCRS`) now goes into a
  CRS that has transformations of its own as PROJ 9.9.0 takes it there: its shift, then each of
  PROJ's transformations from the hub CRS to the other CRS. terrio picked one transformation on each
  side separately and left the point unshifted where neither covered it. `+proj=longlat
  +ellps=bessel +towgs84=598.1,73.7,418.2,0.202,0.045,-2.455,6.7` into OSGB 1936 at (10°, 50°) is
  now (9.998814, 49.998857), as in PROJ, where terrio left the point unchanged (153 m). A Bessel
  `BOUNDCRS` to ED50 into OSGB 1936 now uses ED50's direct transformation to OSGB36, as PROJ does
  (1.2 m before). A bound CRS to DHDN into ETRS89 now uses DHDN's own transformations to ETRS89 (up
  to 167 m before). Refs #1012 (item 21). (#1243)
- A WKT 2 `BOUNDCRS` whose transformation terrio does not apply now warns, through each transformer
  using it (its warning handler, by default `take_warnings`). Before, its points were placed by the
  ballpark without a word. The warning names the transformation and why: its target CRS is a
  `BOUNDCRS` itself, its target is a WKT 1 `GEOGCS` terrio does not read, or it is not a Helmert
  transformation (an NTv2 grid). A `BOUNDCRS` to a `BOUNDCRS` is no longer chained through: PROJ
  9.9.0 links such CRSs by its ballpark, and (10°, 50°) stays (10°, 50°) into WGS 84, ED50 and
  ETRS89, where terrio applied both shifts. Requested by RustGIS; refs #1012 (item 12). (#1258)
- A WKT whose datum has an EPSG ID under another name (`DATUM["Local datum",...,ID["EPSG",6806]]`)
  is now transformed as PROJ 9.9.0 transforms it. PROJ reaches the datum's CRSs from it by its
  ballpark, of unknown accuracy, and then searches through other datums. Before, terrio placed such
  a CRS by its code's transformations. A renamed Monte Mario (Rome) now goes through Monte Mario, 72
  m from EPSG:4806's own transformation. A renamed Tokyo 1892 goes through Tokyo (390 m), a renamed
  Georgia Geodetic Datum through Pulkovo 1942 (7 m), and a renamed ATRF2014 through GDA94 (1.7 m).
  PROJ's datum pivot is now also followed into a target CRS it cannot find by its name (ONGD14
  renamed, 1.2 m), and under the code's name it takes only the first of the datum's CRSs with
  transformations. Refs #1012 (item 7). (#1266)
- Points between a compound CRS and ellipsoidal heights are now placed as PROJ 9.9.0 places them
  when no geoid grid is found. PROJ then goes between the heights by its ballpark vertical
  transformation, which keeps them. Chained with it, every horizontal transformation is of unknown
  accuracy, so PROJ uses the one of the smallest area that holds the point. From WGS 84 (3D) into
  OSGB36 / British National Grid + ODN height (EPSG:7405), (-2°, 54°) now goes through OSGB36 to WGS
  84 (3), as in PROJ, not (6), 5.2 m away. From WGS 84 (2D), which has no heights, (6) is still
  used. Heights PROJ moves by a geoid model without grid (from Saba and Sint Eustatius heights, up
  to 42 m) are now moved, and ETRS89 + EVRF2000 Austria height (EPSG:9500) to ETRS89 + NN2000:2018
  height (EPSG:5942) is no longer 314 m from PROJ outside Austria. Refs #1012 (item 47). (#1282)
- Points between a CRS without heights (WGS 84 (2D), a projected CRS) and a geocentric or geographic
  3D CRS are now placed as PROJ 9.9.0 places them. PROJ keeps the height through the datum shift
  then (`push v_3` before it, `pop v_3` after) and converts it to or from geocentric coordinates on
  the geocentric CRS's own ellipsoid; terrio ran the shift on geocentric coordinates, as PROJ does
  only from WGS 84 (3D). WGS 84 (2D) at (0°, 0°, 0 m) is now X = 6378136 m in PZ-90 (geocentric)
  (EPSG:4922), as in PROJ, not 6378137 (1 m off; up to 4.4 m for WGS 72BE, 48 m for LUREF), and back
  into WGS 84 (2D) the height is PROJ's (102.843 m from WGS 72BE, not 100 m). Transformations PROJ
  runs between geocentric CRSs (PZ-90 to PZ-90.11 (1), ETRS89-GBR [OSNet v2009] to Xrail84 (1))
  still move it, and so does a CRS's own `+towgs84` into a geocentric CRS, as before. Refs #1012
  (item 8). (#1295)
- terrio-crs builds a CRS's internal definition once per `SpatialRef` and reuses it, so the
  accessors that need it (`is_geographic`, `has_height`, `geographic_code`,
  `has_north_east_axis_order` and about 20 more) no longer re-read the WKT or PROJ string on every
  call. In a release build, seven accessors on ESRI's British_National_Grid WKT take 7.6 µs instead
  of 220 µs; on EPSG:27700, 11.7 µs instead of 69 µs; on a PROJ string, 12.7 µs instead of 86 µs.
  Results do not change. (#1072)
- A WKT CRS keyword with only its name, such as `GEOGCS[x]` or `PROJCRS["WGS 84"]`, is now refused
  as a CRS definition. `SpatialRef::parse`/`parse_literal`, the CLI's CRS options and Python's
  `CRS.from_user_input`, `CRS.from_wkt` and `CRS.from_string` raise an error naming the keyword, as
  they already do for `FOO[x]`. (#1041)

### Other changes

- CITATION.cff, the How to Cite docs page and the README citation list Qiusheng Wu, Dominik Strebel,
  Guillermo Morales Sanchez, Nicolas Karasiak and Mavrick Fitzgerald as authors, in that order.
  Dominik Strebel's entry includes his ORCID. (#1185)

## 0.9.0 (2026-11-14)

### Breaking changes

- **Breaking:** an empty, blank or non-UTF-8 `TERRIO_ALLOWED_DRIVERS` now allows no driver; unset it
  to allow every driver (#751).
- **Breaking:** native GML byte output is a standalone XML document rather than a ZIP archive, and
  native MapInfo byte output takes explicit `.mif.zip` or `.tab.zip` names (#851).
- **Breaking (Python):** COG writers in `terrio.rio` report `COG`, not `GTiff`, in `driver`,
  `meta["driver"]` and `profile["driver"]` (#840).
- **Breaking (Python):** an oversized `terrio.rio` window read raises `ResourceLimitError`, a
  `MemoryError` subclass, instead of `RasterioIOError` (#862).
- **Breaking (Python):** anonymous SQLite buffers without a GeoPackage application id need a `.gpkg`
  or `.mbtiles` filename in `terrio.pyogrio` (#966).
- **Breaking (Rust API):** `terrio::vector::read_geoparquet_sparse` takes a fifth argument,
  `columns`; pass `None` to read every field, as before (#745).
- **Breaking (Rust API):** `FlatGeobufInfo` gains the public fields `has_z` and `has_m` (#880);
  `transform_bounds` samples 23 points per edge, endpoints included, instead of 21 (#908); a missing
  or failed velocity grid gives `MissingGrid` instead of `Crs` (#937).
- **Breaking:** Krovak WKT 1 without `AXIS` or Esri `XScale`/`XYPlaneRotation` parameters now
  defaults to south-west axes rather than east-north, and WKT projected CRSs follow their `AXIS`
  nodes (#1015).

### Features

- `terrio.pyogrio` reads GeoParquet files: `read_arrow` and `open_arrow` hand out their Arrow
  record batches as pyogrio does through GDAL's Arrow stream, with GDAL 3.13.3's `meta` (the
  fields as OGR has them, structs flattened, the declared geometry type, `EPSG:4326` for a file
  without a CRS), and `read_dataframe(..., use_arrow=True)` builds its GeoDataFrame from them, as
  `geopandas.read_file(path, engine="pyogrio", use_arrow=True)` asks. Unlike GDAL, whose
  `skip_features` skips the file's rows before `bbox` filters them, the range is taken from the
  rows the rectangle keeps, as `read_dataframe` takes it. Arrow reads of other formats still
  raise `NotImplementedError`.
- `open_stream` takes `columns=[...]`, the fields to keep (a struct column by its name keeps its
  `name.member` fields), and the Arrow export of a GeoParquet stream (`__arrow_c_stream__`,
  `terrio::arrow::open_geoparquet` in Rust) hands out the record batches the file holds, without
  converting them to features, as GDAL's Arrow stream does: the columns keep their Arrow types
  (structs and lists included, where the export flattened them into fields and JSON text before),
  the geometry columns are tagged as GeoArrow extension types with their CRS (OGC:CRS84 when the
  file names none, as geopandas reads it, where GDAL names it EPSG:4326), and the bounding-box
  covering column is left out unless asked for. `bbox` skips row groups by their statistics, then
  rows by the covering column, read alone first (or by the geometries' bounding boxes without
  one). On 12 cores, the 664,000 polygons of fiboa's es-nc file (Brotli, 27 row groups) read
  into a pyarrow table in 0.79 s and 761 MB, against 1.56 s and 966 MB through GDAL 3.13's Arrow
  stream (pyogrio) and 2.33 s and 2.0 GB before; a small rectangle of a 533 MB Overture buildings
  file on S3 fetches 4.9 MB in 5 requests, where the whole file was downloaded.
- Commands that take any number of inputs (`mosaic`, `warp`, `concat`, `filter merge`,
  `raster-index`, `vector-index`, `gti-create` and `zonal-stats --raster`) now expand the wildcards
  `*` and `?` in an input's file name themselves, so `terrio mosaic 'tiles/*.tif' out.tif` mosaics
  every GeoTIFF of a folder from `terrio ui`, MCP clients and Windows shells, which pass patterns on
  unexpanded. The `terrio ui` file browser gains an **Add matching files** box for those inputs: it
  counts the files of the listed folder that match a pattern such as `*.tif` and adds one
  `folder/*.tif` line, instead of one path per click. (#776)
- OpenStreetMap PBF decoding now uses the native Rust decoder without osmpbfreader, preserving the
  five supported layer outputs and the existing XML reader. Malformed or truncated blobs and
  unsupported compression are rejected consistently, including informational headers. Metadata,
  dates and header bounding boxes remain unexposed. (#759)
- GeoTIFF readers opened without explicit limits now take their chunk decoding limit from the
  `TERRIO_TIFF_MAX_CHUNK_BYTES` option (a positive byte count, in the environment or an `Env`
  scope). Python, `terrio.rio`, `terrio.xarray` and the command line can therefore read trusted
  files whose tiles or strips decode to more than 256 MiB, such as pixel-interleaved GeoTIFFs of
  many bands. When the limit refuses a GeoTIFF chunk, the error message now names the option. (#799)
- `TERRIO_HTTP_FOLLOW_CROSS_ORIGIN=NO` keeps a read on the origin of its URL. A redirect to another
  origin (scheme, host or port) is refused before anything is sent there, with an error naming the
  option; redirects within the origin are still followed. The default, `YES`, follows redirects to
  any origin, as before. Until now a read followed up to 10 redirects to any host, and no option
  kept it on the origin it was given (#723). (#793)
- Native HTTPS reads can now trust an additional PEM CA bundle through TERRIO_HTTP_CAINFO or its
  GDAL_HTTP_CAINFO alias. The bundle supplements the compiled Mozilla roots while preserving their
  applied name constraints, certificate-chain verification and hostname verification. Missing, empty
  or malformed explicit bundles refuse HTTPS with a configuration diagnostic; plain HTTP continues
  to work. (#1011)
- Python hosts can confine datum-grid lookup to their effective search directories with
  `terrio.confine_grid_search_paths()` and register encoded grids with `terrio.register_grid(name,
  data)`. Grid lookup refusals now reach the shared warning queue, so Python emits `UserWarning` and
  the CLI reports why a grid was refused, including when transformation fails. The shared warning
  drain also consumes pending standalone CRS diagnostics and deduplicates messages. (#1001)
- GeoTIFF and COG writes honor NBITS for unsigned samples, and compatible copies retain their stored
  width unless explicitly overridden. One-bit palette copies retain one-bit storage and a two-entry
  palette. Selected-overview/AUTO copies preserve their appropriate widths. Wider-domain clipping
  warnings reach the caller, including streamed CLI writes and Python output writes. Resampling
  before scaling or retyping follows the selected GDAL compatibility mode for both packed and
  unpacked sources. (#860)
- The npm package gains `terrio-js/zarr`, a module that reads Zarr arrays over HTTP and nothing
  else: `openZarr(url, { array })`, then `read({ window, bands })` returns one typed array per band.
  It is 0.53 MB (0.19 MB Brotli), against 2.56 MB Brotli for `terrio-js/core`. It reads as fast as
  `terrio-js` and opens about 40% sooner. Its CRS is the EPSG code the store names. Remote file and
  object reads reject exposed Content-Range intervals that do not match the requested bytes,
  including overflowing intervals; hidden CORS headers retain the existing length/HEAD fallback.
  Oversized PROJJSON EPSG identifiers are rejected instead of truncating. The stricter _CRS URL
  matching also applies to native Python/CLI and the full JS module: noncanonical numeric-tail URLs
  no longer supply an EPSG code, while valid stored PROJJSON/WKT fallbacks remain available. (#900)
- `terrio_crs::Transformer` (and `terrio::crs::Transformer`) gain `inverse()`, which builds the
  transformer of the other direction with the same options and the coordinate epochs swapped. They
  also gain `transform_slice` and `transform_slice_or_nan`, which transform points in place. The
  second marks every point that fails as NaN and carries on, as PROJ's `proj_trans_generic` does
  (PROJ marks them `HUGE_VAL`). That includes points refused under the strict options. A point
  motion whose velocity grid is missing or failed to download now fails with `MissingGrid` instead
  of `Crs`. The docs now say to share a transformer through `Arc`, and a test asserts that it is
  `Send + Sync`. (#937)
- Added `SpatialRef::to_proj4()`, which writes a CRS's PROJ string as PROJ 9.8.1 writes it
  (`projinfo -o PROJ`, pyproj's `CRS.to_proj4()`), or `None` for a CRS PROJ has none for. It is also
  available as `terrio crs CRS --proj4`, Python `crs_to_proj4(crs)` and JavaScript
  `crsToProj4(crs)`. (#958)
- Added `SpatialRef::to_wkt1_strict()`, which writes a CRS's WKT 1 without GDAL's
  `EXTENSION["PROJ4", ...]`, as PROJ 9.8.1 exports `WKT1_GDAL`. It returns `None` where PROJ writes
  no WKT 1, or where the WKT 1 would need the extension. It is for formats whose readers ignore the
  extension, such as a shapefile `.prj`. It is also available as `terrio crs CRS --wkt1-strict`,
  Python `rio.CRS.to_wkt1_strict()` and `crs_to_wkt1_strict(crs)`, and JavaScript
  `crsToWkt1Strict(crs)`. `to_wkt()` keeps its API. (#974)
- `terrio-crs` reads and writes GeoTIFF GeoKeys without the `terrio` crate:
  `SpatialRef::from_geokeys(directory, doubles, ascii)` reads a CRS as GDAL does, and
  `SpatialRef::to_geokeys()` gives a CRS's keys. The GeoTIFF and LAS writers now write Gnomonic and
  Orthographic at their centre (ProjCenterLong/LatGeoKey), New Zealand Map Grid as method 26, a
  linear unit without an EPSG code as a user-defined unit with its size, and south-orientated
  Transverse Mercator as method 27; the last two were written as ESRI PE citations, and the first
  two at the natural origin. (#981)
- Added Eckert IV (`+proj=eck4`) and Natural Earth (`+proj=natearth`) to terrio-crs's default build,
  ported from PROJ 9.8.1's `eck4.cpp` and `natearth.cpp`. They no longer need the
  `wbprojection-fallback` feature, a feature that grew the optimized wasm build from 1.5 MB to 3.9
  MB (0.91 MB to 1.25 MB gzipped) when `docs/crs-footprint.md` measured it, before this release.
  ESRI:53012, 53077, 54012 and 54077 (Sphere and World Eckert IV and Natural Earth) are now listed
  and computed in the default build. In `terrio`, which enables the fallback, both methods now use
  the native port instead of wbprojection's. (#988)
- `SpatialRef::axis_order()`, `projection_params()`, `body()` and `is_earth()` (in `terrio-crs`, and
  forwarded on `terrio::crs::SpatialRef`) describe a CRS as PROJ 9.8.1 reads it: the order of its
  first two axes (`AxisOrder::EastNorth`, `NorthEast`, `Other`, `Unknown`), the method and
  parameters of its PROJ string (`ProjParams`), and the celestial body it is on. `terrio crs CRS`,
  and so its MCP tool, prints them as `Axis order`, `Body` and `Method` lines. (#993)
- `terrio-crs` 0.2.4, on crates.io, carries the CRS features and fixes above; it removes nothing
  from 0.2.3's API, and no longer turns on serde_json's `preserve_order` for dependents' builds.

### Performance

- A `Raster` read lazily from a file, such as a GeoTIFF (`open_raster(path, lazy=True)`,
  `rio.open`, the xarray backend), can be read from several Python threads at once: `read`,
  `read_mask` and `numpy.asarray` raised `RuntimeError: Already borrowed` when a read overlapped
  another. An overlapping read takes another reader of the same path, opened from the process-wide
  caches (its first bytes are not requested again) and kept, up to four, for the next overlapping
  read. Each reader has its own file handle, and their decoded chunks are cached separately under
  the one block-cache byte cap. A relative path is resolved when the raster opens, so a later
  `os.chdir` does not change the file read, and a reader opened on another thread takes the options
  of the thread that opened the raster (an `Env` such as `GDAL_DISABLE_READDIR_ON_OPEN=EMPTY_DIR`).
  Other rasters, including those decoded whole when they open (formats read whole and local VRTs),
  and the other methods, are still one call at a time.
- A remote read of a long range through the block cache, such as a GeoParquet row group or a run
  of COG tiles, is fetched as up to 8 parallel requests of at least 1 MiB each instead of one at
  the pace of a single connection (#741). `TERRIO_HTTP_MULTIRANGE=SERIAL` keeps one request.
- A selection of GeoParquet fields decodes only their columns and the geometry, and fetches only
  their column chunks from a URL: `open_stream(columns=...)`, `terrio convert --select` (without
  `--where` or `--sql`, which may name other fields), and JavaScript's `openUrl(...).read()`,
  which takes `columns` too.
- GeoParquet reads decode row groups in parallel, a window of as many as there are threads at a
  time, and read remote files in place: `open_vector` and `open_stream` on a URL fetch the footer,
  then only the column chunks of the row groups the filter keeps, by range requests, instead of
  downloading the whole file.
- Multi-chunk window reads of a GeoTIFF keep the decoders of their worker threads for the next
  read of the same open raster, instead of opening one per worker, which reads the image's whole
  chunk offset and byte count tables, on every read. 640 x 640 reads of a GeoTIFF in 481,000
  tiles went from 130 to 5.7 ms on 32 threads, with the block cache off. An open raster keeps up
  to one decoder per thread, each holding its image's tables (16 bytes a chunk).
- MBTiles archives are read in place (#693). Opening one reads its schema and metadata from the
  file, mapped into memory on native builds, and each tile is read when asked for, by a lookup in
  the index on `(zoom_level, tile_column, tile_row)` that MBTiles writers create (or, for the
  `map` and `images` layout, in `map`'s index and `images`' `tile_id` index). An archive was read
  whole and every tile copied again, so peak memory was several times the file's size. `terrio
  info` of a 2 GB archive of 10,240 tiles took 10 s, read the whole 2,019 MB from disk and peaked
  at 7.8 GB of memory; it now takes 0.17 s, reads 10.6 MB (with the kernel's read-ahead) and peaks
  at 83 MB. A 600 x 600 window read takes 0.29 s, 27.3 MB and 98 MB instead of 4.6 s, 2,019 MB and
  7.8 GB. An archive without such an index has the rowids of its tiles listed on opening, from
  their key columns only, without reading tile bytes, unless those columns follow `tile_data` in
  the table (as `tile_id` does in mbutil's unindexed `images`): the bytes before them, and a
  corrupt tile among them, are then read on opening. An index whose order the lookup cannot follow
  (a descending constraint, a column collation) is not used. Opening an MBTiles archive from
  memory keeps the bytes but no longer copies the tiles. Listing a zoom level's tiles now lists
  the rows of the `tiles` table, or of `map`, including a row whose `tile_data` is not a blob or
  whose `tile_id` names no image (reading it gives no tile); a raster opened from the archive
  takes its tile size from the first listed tile that has bytes. A NULL `tile_id` matches no
  image, as in the `tiles` view's join. Of rows with the same key, the last is read, even if it
  holds no tile; a row whose column is outside its zoom level's grid (`tile_column >=
  2^zoom_level`) is passed over. A raster opened from an archive without `bounds` takes its extent
  from the listed tiles, including rows without bytes.
- A `WarpedVRT` over a dataset terrio opened for reading now reads and warps each source window
  in one call that releases the GIL, so reads on several Python threads, such as a server
  answering tile requests on threads, no longer wait for each other's warps as in 0.8.0. The
  window is held once, in Rust, where no other thread can change it. These keep 0.8.0's read-only
  window, warped with the GIL held: datasets opened for writing or update, opened at an
  `overview_level`, or whose `_read_level` is replaced; another `WarpedVRT` as the source;
  complex bands; and float32 bands warped in a 32- or 64-bit integer type, or float64 bands in a
  64-bit one. The pixels are the same on both paths.
- `warp` of a `Raster` in memory releases the GIL for the whole warp: it takes the raster's
  shared pixels (no copy) and warps them after releasing it, so warps from Python threads
  (rioxarray-style `reproject` of xarray arrays on a thread pool) overlap. 96 nearest-neighbour
  warps of 3000 x 3000 on 12 threads of a 12-core machine took 2.36 s instead of 3.8 to 4.4 s.
  Other Python threads now run during the warp and may use the raster; the warp reads the
  pixels it was called with.
- Reads of a remote Zarr store keep up to 32 requests in flight, whatever the number of cores.
  Its chunks were fetched on terrio's thread pool, one blocked thread per request, so a read
  had as many requests in flight as the machine has cores. A 512 x 512 window of the 128 bands of
  one year of the OlmoEarth v1.3 embeddings store on source.coop (18 inner chunks, 66 MB, a server
  answering in about 0.8 s) took 6.6 to 7.2 s on 12 cores and 9.2 to 10.7 s on 4; it now takes
  5.3 to 5.7 s and 4.5 to 5.9 s. The bands and chunks of a read share one budget of requests,
  smaller when large chunks would take more than half the memory the process can use (per read:
  reads running at once each have their own), and no chunk is requested once one has failed.
  Local stores and WebAssembly are read as before.
- A remote read requests the separate byte runs of a window (a COG window over several tiles)
  in parallel, up to 8 at once, through the process-wide connection pool, as GDAL's default
  `GDAL_HTTP_MULTIRANGE=PARALLEL` does; `TERRIO_HTTP_MULTIRANGE=SERIAL` (or the GDAL name)
  requests them one after another. The requests carry the calling thread's options and STAC
  asset policy. A new request starts as each run is stored, so at most 8 responses are held at
  once, and one read's runs stay within half the block cache. A failed run ends the read as a
  serial read would: a request in flight waiting for its response is abandoned within 50 ms, even
  when the response has stalled (a connection being opened still waits for its connect timeout),
  and none is retried or sent after it. Peak memory can rise with many
  readers, from glibc's per-thread arenas (`MALLOC_ARENA_MAX=2` bounds them).
- A KML or KMZ document's layer names are made unique in time linear in its Folders and Documents.
  It took time quadratic in them, and cubic when they shared a name (#630): `terrio info` on a
  1,654-byte KMZ of 4,000 Folders without a name takes 0.10 s, where it took 28.7 s, and on one of
  100,000 named Folders 2.1 s, where it took 24.6 s. The names are the same, in the same order:
  `Folder`, `Folder (2)`, `Folder (3)`, and so on. (#763)
- Multi-chunk GeoTIFF window reads now share one budget of decode worker threads. (#755)
- Coarse sum warps read oversized source windows a strip at a time while retaining the whole-window
  sum result. Chunk planning and strip sizing use the same source/conversion memory estimate, so
  only unsplittable output chunks of at most 2x2 pixels allocate footprint accumulators. (#768)
- `terrio.rio.shutil.copy` writes a COG from its source as the file is written, a row of the COG's
  tiles at a time, its overviews computed as the rows come, instead of first copying the source's
  pixels into the dataset it creates, which held them until it closed. The copy stages bounded
  source slabs instead of unconditionally holding its source's image: copying the issue's 4096 x
  4096 RGB GeoTIFF to a Deflate COG grew the process's peak by 296 to 322 MiB, and grows it by 197
  to 206 MiB (268 to 283, and 145 to 166, with `TERRIO_CACHEMAX=0`), for the same file byte for
  byte. A GeoTIFF larger than `TERRIO_RIO_IN_MEMORY_LIMIT` is copied the same way, without the
  temporary file that held its pixels. A copy whose source has a dataset mask or overviews the COG
  copies, a COG compressed with JPEG, WebP, LERC or JPEG XL, and a smaller GeoTIFF still hold the
  source's pixels until they are written. (#797)
- The decoders that the worker threads of a GeoTIFF window read leave for the next read (#700) are
  kept within one budget for all the open readers of the process, 256 MiB by default, where each
  reader kept up to one per thread whatever the others held. Each spare decoder holds its image's
  chunk offset and byte count tables, 16 bytes a chunk, so 24 open rasters of 490,000 tiles held 6.1
  GiB on 32 threads; they now hold 0.6 GiB. A decoder given back past the budget closes the least
  recently used decoders of the other readers, which open theirs again on their next read. Readers
  whose decoders fit the budget together read as before. (#856)
- Zarr reads unshuffle Blosc bit-shuffled chunks 8 × 8 bits at a time instead of one bit at a time,
  in Python, the CLI and terrio-js: unshuffling 4.7 MB of int8 TESSERA embeddings took about 100 ms
  in terrio-js before. (#866)
- Zarr reads fill a region's missing chunks by doubling the filled part instead of copying the fill
  value one element at a time: with a non-zero fill such as NaN, the fill took 36 ms of a 40 MB read
  in terrio-js before. (#867)
- Zarr reads convert a window a row at a time when its columns are contiguous (the usual C-order
  layout) instead of one element at a time: the conversion took 12 ms of a 40 MB read in terrio-js
  before. (#868)
- GeoParquet reads decode WKB geometries straight from the column's bytes, without copying each
  value, in Python, the CLI and terrio-js: decoding took 0.82 s of a 3.0 s read of 90k polygons in
  terrio-js before. A geometry whose collections nest more than 64 deep (GeoParquet or GeoPackage)
  now reads as no geometry instead of overflowing the stack; real files nest a few levels at most.
  (#869)
- terrio-js `RemoteDataset.read` without a bbox takes the layers it read instead of copying every
  feature: the copy took 0.41 s of a 3.0 s read of a 90k-polygon GeoParquet file. It applies to
  GeoParquet, FlatGeobuf and PMTiles. (#874)
- terrio-js `toGeoJSON` is faster and uses less memory: 90k polygons take 0.65 s instead of 3.6 s,
  and layers whose GeoJSON text passed 4 GB (664k polygons) no longer run out of wasm memory. The
  objects are the same, except that strings with control characters are now escaped (they made the
  text invalid JSON before), property numbers that are not finite become `null` (coordinates keep
  them), and in a list of coordinates where only some have a height, the others get `NaN`. (#875)
- terrio-js in Node.js, Deno and Bun splits a remote Zarr shard read into as many requests as it
  keeps in flight (12), instead of runs of up to 1 MiB: 128 bands of a 192 × 192 TESSERA window (4.3
  MB in 36 inner chunks of one shard, from Europe to S3 us-west-2) now take 2.29 s instead of 4.86
  s, together with #871 and #872. Browsers keep the runs. (#873)
- terrio-js opens a remote Zarr v3 array that has no consolidated metadata in one round trip fewer:
  the array's `zarr.json` is now asked for together with the root's documents, instead of after they
  came back. A store with consolidated metadata, and every v2 store, pays one request in vain.
  (#872)
- terrio-js opens remote files with large headers in fewer round trips: while a file opens, each
  request is at least as long as the bytes read so far, up to 4 MiB. An OpenAerialMap COG of 93456 ×
  52031 pixels, whose IFDs and tile tables fill 655 KB, now opens in 4 sequential requests instead
  of 8. This applies to every format terrio-js opens by URL (COG, PMTiles, COPC, FlatGeobuf,
  GeoParquet); Zarr opens are unchanged. (#876)
- terrio-js keeps 12 remote requests in flight in a sliding window, the next starting as soon as one
  ends, instead of sending batches of 12 that each waited for their slowest request. When a request
  of a remote read fails while the other bodies are still streaming (a refused Zarr shard, for
  example), the read now returns the error and cancels those bodies, without keeping the bytes they
  had read; before, a Zarr read did not return. A server that ignores `Range` sends the file once:
  the other bodies in flight are cancelled. (#871)
- JPEG COGs and other pixel-interleaved (RGB) GeoTIFFs read faster: with a local Sentinel-2 TCI JPEG
  COG in terrio-js, first reads take 27% less time and warm reads 20% less. In `terrio-js/threads`,
  these loops were what made JPEG reads slower than in the single-threaded module (warm 76 against
  49 ms); the two now read at the same speed. (#896)
- GeoPackage feature pages materialize attributes only for requested records. Skip and limit are
  applied during native SQLite traversal. Spatially filtered pages inspect candidate geometry blobs
  and count matching features before decoding selected records' attributes. Feature values, FIDs,
  table order, layer selection, fields and CRS are preserved for file and in-memory reads. (#893)
- GeoTIFF and COG reads backed by a SparseFile decode prefetched tiles on the thread pool, including
  terrio-js/threads remote reads. Worker initialization can fall back to the primary decoder without
  fetching an evicted header again. Sparse cache misses retain Error::Io with a typed NotFetched
  cause instead of stringified InvalidData, allowing missing chunk bytes to be fetched and retried.
  (#898)
- terrio-js now fills unused request slots by fetching long merged ranges as parallel, block-aligned
  pieces in Node.js, Deno and Bun, preserving requested byte coverage. With default 64 KiB blocks,
  splitting can begin at 512 KiB and fill twelve concurrent request slots. More requests can add
  per-request cost or rate-limit pressure; there is currently no JavaScript disable switch. Initial
  opening probes and browser grouping remain unchanged. (#1017)
- Sparse nearest-neighbour GeoTIFF reads batch the sampled data, mask and UInt16 alpha chunks before
  decoding, reducing retry rounds while preserving lazy I/O and decoded-cache hits. Sparse buffering
  stops speculative read-ahead at the current sparse block boundary; explicit large reads retain
  batched missing-range discovery. (#828)

### Fixes

- A VRT source with fractional `SrcRect` or `DstRect` offsets is read within its rectangles (#702).
  A window with as many source pixels as output pixels was copied one for one whatever its offsets,
  so `bilinear`, `cubic` and `average` returned the source pixels a fraction of a pixel from where
  the rectangles place them, as in the mosaics `terrio mosaic` writes onto a grid a fraction of a
  pixel off a source's: it is now copied only at the same scale on whole-pixel offsets, and
  otherwise resampled by the source's method (`nearest` takes the nearest pixels). A fractional
  window was also widened to whole output pixels, and its source window with it, so pixels outside
  the `SrcRect` reached the output for every method. A source now reads only the pixels that meet
  its `SrcRect`; a method sampling a point writes only the output pixels whose centres are inside
  the `DstRect`, and an area method gives an output pixel partly inside it the part of the source
  inside it. A ramp `0, 10, …, 70` mosaicked a quarter pixel east with `bilinear` or `average` gives
  `2.5, 12.5, …, 62.5` instead of `0, 10, …, 60`, and the pixels `[10, 20]` of `[10, 20, 30]` placed
  a quarter pixel east sum to `[7.5, 17.5, 5]` instead of `[7.5, 17.5, 27.5]`. Reads of such a VRT
  by windows now give the pixels of a whole read: a window of one pixel at the source's resolution
  was copied whatever its offsets. The VRT `terrio mosaic` writes now gives each source its whole
  raster as `SrcRect`, with a `DstRect` that runs past the mosaic's edges where the source does, so
  that a kernel at the edges of a `--te` extent still reads the source's pixels past them.
- A feature-service query URL (`f=json`, `f=pjson`, `f=pbf` or `resultRecordCount=`) or a WFS
  `GetFeature` URL whose name points to no driver is refused before any request when no allowed
  driver (`set_allowed_drivers`, `TERRIO_ALLOWED_DRIVERS`) could read its answer: for `open_vector`
  and `list_layers`, none of the ESRIJSON, ESRIPBF, GeoJSON and GML drivers (nor GDAL, with the
  `gdal` feature); for `open` and `info`, which read a raster answer as a raster, no raster driver
  either. They requested it and read the start of its answer (6,000 bytes for a feature-service
  query) before refusing it (#722). Otherwise the answer is requested and checked against what it
  holds, as before.
- `terrio.rio` keeps a color interpretation other than red, green and blue on three Byte bands,
  or four compressed with WebP, where its GeoTIFF writer makes them RGB unless told otherwise:
  in a COG, set on the dataset or copied by `shutil.copy(..., driver="COG")` (#717); in an
  update (`r+`) of a GeoTIFF or a COG; and in a GeoTIFF written with `photometric="ycbcr"`.
  `terrio.rio` told the writer only the bands whose interpretation was not gray, then
  undefined, so `undefined` x 3 read back as `undefined, green, blue`, and
  `gray, undefined, undefined` as RGB. These bands are still red, green and blue by default, and
  a COG writer, or one in YCbCr, now reports that before the file is written. Other GeoTIFFs and
  COGs are written as before.
- Under `TERRIO_DISABLE_READDIR_ON_OPEN=EMPTY_DIR`, or its other name
  `GDAL_DISABLE_READDIR_ON_OPEN`, a local GeoTIFF no longer takes overviews from an `.ovr` beside
  it. They served its reduced reads (`terrio translate --outsize`, a `terrio.rio` read with a
  smaller `out_shape`), so a file placed next to the dataset changed the pixels read (#720). The
  commands that manage an external `.ovr` (`terrio overviews --external`, and the Rust and Python
  overview functions) still read it under the option; the `.msk`, `.aux.xml` and `.ovr.msk` beside
  the GeoTIFF still follow the option, as before.
  `terrio.rio` follows both names of the option: under the `TERRIO_` name it still applied an
  `.aux.xml` sidecar's tags, band descriptions, scales, offsets, units, color interpretations and
  nodata, and read RPC sidecars. Under the option, its `files` no longer lists the `.aux.xml`,
  `.ovr`, `.msk`, world and RPC files, which are not read, nor a `.hdr` other than the header of an
  ENVI or EHdr raster.
- `terrio.rio` writes JPEG 2000 to a `.jp2` path opened for writing without a driver:
  `driver_from_extension` names the driver `JP2OpenJPEG`, which `open(..., "w")`,
  `shutil.copy` and `terrio.xarray`'s `to_raster` refused in 0.8.0 (`DriverCapabilityError`,
  `DriverRegistrationError`). Their driver names are now read as the driver allow-list reads
  them, so `JP2OpenJPEG`, `JPEG2000`, `JP2KAK`, `JP2ECW` and `JP2MrSID` write terrio's JP2, as
  `MemoryFile` already did with `JP2OpenJPEG`; the file reads back with `driver == "JP2"`.
  `terrio.rio`'s writers still refuse a name with whitespace around it. The other writers (`-f`
  on the command line, `Raster.write(driver=...)`) read names the same way, without the
  whitespace around them: `JP2MrSID`, the one of these names they refused, now selects JP2.
- A polar stereographic CRS on an ellipsoid projects the pole it is centred on to its false
  origin, and refuses the opposite pole. In 0.8.0 its own pole failed to project, and the opposite
  pole, which no coordinates represent, came out about 10²³ m away: EPSG:3413, 3031, 32661 and the
  other ellipsoidal polar stereographic CRSs, of variants A and B (spherical ones were right). A
  `sum` into a longitude and latitude grid whose edge is the pole now writes the row along it: from
  10,000 km of 10 km EPSG:3413 pixels centred on the North Pole into 1° pixels from 80° N to
  90° N, none of the 360 pixels along the pole was written, and the grid held 36,675.8 of the
  37,044.5 it now holds (1% less). The longitude and latitude grid suggested for a raster that
  covers its pole now reaches the North Pole exactly, over every longitude, and reaches the South
  Pole to within one pixel, as its height rounds down: for the same raster, it spanned 30.5° N to
  46.0° N, and now 30.4° N to 90° N.
- `terrio.rio` keeps a PixelIsPoint raster (`AREA_OR_POINT=Point`) PixelIsPoint when it writes a
  GeoTIFF or COG. `shutil.copy`, a writer given `update_tags(AREA_OR_POINT="Point")`, an `r+`
  update of a PixelIsPoint GeoTIFF and `terrio.xarray`'s `to_raster` wrote it as PixelIsArea in
  0.8.0, whole or in rows. The tag now reaches the GeoTIFF writer, which writes the raster type
  with the tie point at the centre of pixel (0, 0); the transform is unchanged. The raster type
  needs a CRS, the dataset's or its GCPs': without one, the raster is still written PixelIsArea,
  now with a `UserWarning` saying so.
- `terrio.xarray`: an object whose `.terrio` (or `.rio`) accessor was used is freed as soon as it
  is dropped. xarray's accessor registration keeps a reference cycle (the object caches its
  accessor, which refers to the object) that only the cyclic garbage collector frees, and that
  held the pixels of every object `.terrio` touched, including views of each variable that
  `write_crs` reads internally, so that a loop loading arrays could keep gigabytes. The object now
  caches only the accessor's state, and each access returns a new accessor over it, so
  `da.terrio is da.terrio` is False.
- A build with the `gdal` feature and without the default features
  (`--no-default-features --features gdal`) compiles. The GDAL backend formats the date-time
  fields it reads with chrono, whose formatting needs its `alloc` feature, and only the
  `parquet` feature turned it on (through arrow-array); the `gdal` feature now enables it. CI
  checks that build in the GDAL backend job (#732).
- `WarpedVRT` raises `WarpOptionsError` when `src_alpha` is not one of the source's bands. In
  0.8.0, a negative value could make another band the alpha, and a value out of range raised
  `IndexError` when the VRT was read.
- `TERRIO_ALLOWED_DRIVERS` set but empty, blank or not UTF-8 allows no driver: it allowed every
  driver, as the option unset does. `terrio.rio` no longer opens a `MEM:::DATAPOINTER=` name under a
  raster list that allows nothing, from this option or from `set_allowed_drivers([])`. A thread's
  scope (`terrio.rio.Env`, `config::push_scope`) now only narrows the list outside it on the calling
  thread. Work on Terrio's own pool does not inherit that scope yet; #761 / #769 tracks that
  separate fix. A scope that set the option to an empty value or to other drivers, or unset it,
  lifted or replaced the environment's list on its thread: a process limited to `GTiff` opened an
  Esri ASCII grid there (#721). The option is documented in `docs/remote-data.md` and
  `docs/python.md`. Breaking: an environment that sets the option empty (a blank templated variable,
  say) now opens nothing; unset it to allow every driver. (#751)
- netCDF-4 subdatasets now follow GDAL's definition order for tracked groups and name order for
  untracked groups. Unqualified multi-variable opens select the first data variable in that
  corrected order; explicitly selected variable pixels remain unchanged. (#752)
- Unreferenced raster outputs no longer gain georeferencing: JPEG 2000 omits its GeoJP2 box,
  PNG/JPEG/WebP omit world files, and GeoTIFF/COG omit tie points. Translate, convert and pipelines
  preserve absence unless bounds or explicit output options assign a transform; whole GDAL reads
  retain transform presence separately from fallback pixel coordinates. A CRS alone remains written
  as before. (#753)
- Area-based warp resampling now uses the valid source area inside each output footprint and its
  chunk window, fixing empty coarse thumbnails and biased edge weights (#703). Invalid transformed
  bounding corners leave pixels empty; zero-width footprints retain the documented half-open edge
  behavior. (#756)
- A local GeoJSON or GML file whose name points to no driver (`data`, `data.txt`, a GML saved as
  `.xml`) is read by its content, as a remote response under such a name is: `open_vector`, `open`,
  `list_layers`, `info`, `convert`, `terrio.open_vector` and `terrio.pyogrio` failed with "format
  not recognized". JSON without a GeoJSON root `type` is still not recognized, and an allow-list
  refuses such a file as before. Builds with the `gdal` feature read it with the GeoJSON or GML
  driver, and with GDAL only when that driver refuses it (#715). (#760)
- Shapefiles with a nonempty `.prj` that contains prose, a URL, malformed WKT or trailing
  non-definition text now open without a CRS and emit a sanitized warning. Python pyogrio reads also
  warn and supply no CRS when pyproj rejects a retained definition, allowing the features to load.
  (#762)
- Zonal statistics now opens and reads raster paths under the calling thread's scoped options on
  helper threads, including driver restrictions and sidecar-discovery settings. This closes the
  scope-propagation gap disclosed in #751. (#769)
- COGs written a strip at a time now spool compressed tiles beside the output, or in
  TERRIO_TMPDIR/CPL_TMPDIR when configured, avoiding space consumption on the system drive. The
  selected spool directory must permit creating files, even when replacing a writable output file;
  use an override when needed. (#770)
- `terrio.rio` no longer changes the process's warning filters when it multiplies affine transforms.
  `transform.compose` and `apply` entered `warnings.catch_warnings()` on every product, to silence
  affine 3's deprecation of `*`, and so did `windows.transform`, `windows.bounds`, the datasets'
  `window_transform` and `window_bounds`, and `array_bounds` of a rotated grid. Each change made
  Python forget the warnings it had shown, so a warning shown once per location (Python's default)
  was shown again on every tile request: 151 to 160 times for 192 requests on 8 threads, against
  once now. The filter list, which the whole process shares, was also replaced from reader threads,
  so concurrent reads could leave affine's `ignore` filter in place. The products are now computed
  from the transforms' coefficients, in affine's order, so they are unchanged to the bit and warn
  nothing. `WarpedVRT` of a given size no longer raises affine's `PendingDeprecationWarning` either.
  The xarray accessor checks a nodata value with NumPy's floating-point error state instead of a
  warning filter, and `terrio.pyogrio` changes the filters to parse date-times only on pandas 2, to
  silence its warning about mixed time zones. (#778)
- Datum shift and geoid grids named by a path in a CRS definition (`+nadgrids=/data/a.gsb`,
  `./a.gsb`, `../a.gsb`, including inside a WKT1 `PROJ4` extension) are no longer read once grid
  search paths are set from code (`set_grid_search_paths(Some(..))`, Rust and Python): they are
  treated as missing, so a CRS from untrusted input cannot make a transform read arbitrary files.
  Relative grid names must stay inside the search directories (`sub/grid.gsb` works,
  `a/../../etc/hosts` is refused), and only regular files of at most 2 GiB are read, so FIFOs and
  devices such as `/dev/zero` are never opened. Without search paths set from code, a grid named by
  a path is still read from it, as PROJ does. (#781)
- A KMZ archive is read from its first KML file at the root of the archive, in the order of its
  entries, whatever its name, and an archive holding two entries with the same name is refused as
  invalid data. With `a.kml` before `doc.kml` at the root, terrio read `doc.kml`; of two entries
  named `doc.kml`, it read the second (#725). (#789)
- With `TERRIO_WBVECTOR_FALLBACK=YES`, a vector file that only the fallback recognises by its
  content (a GPX, KML or GeoPackage file under a name of no driver, or a GML document that terrio's
  own GML reader refuses) now gives the features `skip_features` and `max_features` ask for. It was
  read whole: `terrio.pyogrio.read_dataframe(path, skip_features=1, max_features=1)` gave all 3 rows
  of a GPX or KML document of 3 points named `.bin`, against 1 under its own extension, and paging
  through such a file returned every row on each page. (#791)
- A GeoPackage read with `skip_features` or `max_features` now gives the features asked for, counted
  after the spatial filter when there is one. It gave every feature of its layers:
  `terrio.pyogrio.read_dataframe(path, skip_features=1, max_features=2)` returned all 5 rows of a
  GeoPackage of 5 points, where the same points in GeoJSON give 2, so paging through a GeoPackage
  layer returned the whole layer on every page. (#795)
- A VRT has the overviews of its first source, at its own scale, so a reduced read of it
  (`read_resampled` and `out_shape` in Python, `terrio translate --outsize`, `terrio warp` at its
  automatic overview) reads its sources' overviews instead of their full resolution. Each of its
  overviews reads every source from the source's own overview of the same scale or, when the source
  has none, from its nearest finer level, and only the first source is opened to list them. A VRT
  reported no overviews: a 256 x 256 read of a one-for-one VRT of a 16384 x 16384 COG decoded the
  whole COG, in 22.9 to 28.1 s and 1,477 to 1,479 MiB, and gave samples of its full resolution
  rather than an overview's pixels; it now takes 0.05 s and gives the COG's own pixels. A VRT with a
  kernel source has no overviews, nor have warped and pansharpened VRTs. (#796)
- EPSG:2985 and EPSG:2986, and WKT 1/WKT 2/PROJJSON definitions of Polar Stereographic variant C,
  now transform with the false origin on the standard parallel and preserve their datums.
  Previously, northings were approximately 2,499 km too large and the EPSG definitions lost their
  datum transformations. Both configurations of `terrio-crs` support the correction. (#803)
- EPT point-cloud reads now apply the calling thread's scoped options to every node, including HTTP
  headers, user agent, driver restrictions and redirect policy. Previously, reads spanning several
  nodes lost options set through `terrio.rio.Env` or Rust configuration scopes. (#804)
- `terrio.rio.shutil.copy` no longer replaces its destination with a raster of zeros when a read of
  its source fails, in the copies that hold the source's pixels until they are written: a GeoTIFF
  below `TERRIO_RIO_IN_MEMORY_LIMIT`, a COG compressed with JPEG, WebP, LERC or JPEG XL, a source
  with a dataset mask, and a source whose overviews a COG copies. An existing destination now keeps
  its content, and no file is left where there was none. The copy raised, but its dataset, with
  zeros (or the nodata value) where the source had not been read, was written in place of the
  destination as a valid raster. (#821)
- On an ellipsoid, the inverse of the polar Lambert azimuthal equal-area projection now refuses
  coordinates beyond the rim of its disk, and infinite ones, as it already did on a sphere:
  `terrio.rio.warp.transform` returns them as infinity, and a warp leaves them nodata. This covers
  EPSG:3571 to 3576, 3973, 3974, 6931 and 6932, and `+proj=laea +lat_0=90` or `-90` on an ellipsoid.
  Before, such coordinates transformed to the opposite pole. A world warped into EPSG:6932 then
  wrote the value along 90° N into the 16,432 pixels of its grid's corners, and none into the 63,109
  pixels of the disk; in EPSG:6931 and 3574, the disk was empty or nearly so. (#822)
- `terrio.network_stats()` counts the bodies terrio sends as `sent_bytes`, in total, per host and
  per file: those of uploads (`PUT`), batch deletes and `POST` requests such as STAC searches. It
  reported 0 whatever was sent, so a 65,822-byte upload to S3 showed `"sent_bytes": 0` (#727). In
  Rust, `FetchStats` gains a `sent_bytes` field. Writes and `POST` requests are now counted per host
  and per file too, as reads are, and the CLI's `--stats` prints the bytes sent. (#823)
- The PNG and GeoTIFF writers now honour `ZLEVEL`, the Deflate level, from 1 (the least effort) to 9
  (the most), 6 by default: for PNG image data, and for GeoTIFF and COG chunks compressed with
  `DEFLATE` or `LERC_DEFLATE`. With the `libzstd` feature, `ZSTD_LEVEL`, from 1 to 22 (9 by
  default), sets the level of `ZSTD` and `LERC_ZSTD` chunks; without it, it has no effect, as the
  documentation now says. Every level gave the same bytes before. A level out of range is now
  refused, by these writers and by the netCDF writer, which used level 1 instead. (#827)
- `set_allowed_drivers` now restricts point clouds too. A list set without a kind applies to
  rasters, vectors and point clouds. After `set_allowed_drivers(["GTiff"])`, the point-cloud readers
  refuse LAS, LAZ, COPC, PLY, E57 and EPT files, LAS bytes and the LAZ tiles of an EPT dataset, as
  they do under `TERRIO_ALLOWED_DRIVERS=GTiff`, and `identify` no longer names LAS.
  `kind="pointcloud"` (Rust: `Kind::PointCloud`) sets a list for point clouds alone. Before, the
  process-wide list left point clouds unrestricted and `kind="pointcloud"` raised. An EPT dataset is
  now written under a list without the LAS family; before, `TERRIO_ALLOWED_DRIVERS` refused it.
  (#829)
- `terrio.pyogrio` now reads every layer of a source that has several. `list_layers` lists each
  layer with its geometry type, and `read_dataframe` and `read_info` read the layer that `layer=`
  names, or numbers from 0, with `skip_features`, `max_features`, `bbox`, `columns` and
  `fid_as_index` applied to that layer. Without `layer`, the first layer is read as before, now with
  a warning naming the other layers. Before, `list_layers` gave one row, and any layer but the first
  raised `DataLayerError` ("could not be opened"), so the second table of a GeoPackage, the later
  folders of a KML document and the routes and tracks of a GPX file could not be read. A vector
  MBTiles or PMTiles archive also keeps `skip_features` and `max_features` now; it ignored them.
  (#830)
- `translate` now resamples a `srcwin` or `projwin` at a fractional offset, read at its own size, at
  that offset by its method, whatever reads its source: Rust `ops::translate`, Python
  `terrio.translate` and `terrio translate` alike. A raster in memory, a dataset from `terrio.open`
  and a format read whole, such as an Esri ASCII grid, used to copy such a window one pixel for one
  by every method but `sum`. Its values sat a fraction of a pixel away from the output's
  georeferencing, and `bilinear` and `average` gave `nearest`'s values. With `srcwin=(0.25, 0, 7,
  4)` on a ramp of ten per column, they now write 2.5, 12.5, …, 62.5, as a GeoTIFF read by window
  already did, where they wrote 0, 10, …, 60. (#834)
- Standalone WebP writes now honor `LOSSLESS=NO` and `QUALITY` by encoding lossy VP8, preserving
  alpha exactly. With no lossy options, output remains lossless; explicit `LOSSLESS=YES` overrides
  quality. Unrecognized `LOSSLESS` values are refused, matching the strict GeoTIFF option. The
  standalone default deliberately differs from GeoTIFF WebP tiles, which default to lossy.
  Whitespace around `LOSSLESS` is ignored. Native path and memory writers share the same behavior,
  and GeoTIFF WebP tiles reuse the same lossy encoder and alpha container code. (#836)
- JPEG 2000 writes now honor `QUALITY` and `REVERSIBLE` on native paths, memory files and
  JavaScript/WASM. Quality follows GDAL's percentage-of-uncompressed-size convention, with
  increasing quality layers supported. With no creation options, output retains Terrio's lossless
  default; rate-limited or irreversible output is labelled lossy, including reversible streams whose
  final quality is below 100. (#837)
- Lazy GeoTIFF opens now retain the underlying read or seek failure while reading headers,
  directories and out-of-line metadata. HTTP status errors, disconnected responses, short range
  responses and refused cross-origin redirects keep their cause instead of appearing as `not a TIFF
  file`; translation stops rather than retrying the entire remote file. Full lazy opens refuse
  unreadable trailing directories instead of returning partial metadata, while inventory and file
  transfers use first-image metadata. (#838)
- EPT appends now apply the reader driver allow-list to the existing dataset and its LASzip tiles
  before acquiring a lock or recovering an interrupted update. Under `TERRIO_ALLOWED_DRIVERS=EPT`,
  both `append_points` and `convert_points(..., append=True)` refuse a LAZ-backed target without
  changing its files, instead of decoding its tiles and adding points. Refusals name the required
  LAZ driver. (#839)
- Terrio raster writers resolve driver aliases to a canonical name before choosing metadata, mask,
  buffering and streaming behavior. Case variants and padded names now produce the same TIFF as
  `GTiff` or `COG`, and writer profiles report the canonical spelling. COG writers now report `COG`
  in `driver`, `meta["driver"]` and `profile["driver"]` (previously `GTiff`), so reusing that
  profile retains COG output. Callers branching on those writer fields must accept `COG`; reopening
  the TIFF still reports `GTiff`. (#840)
- Terrio writes complex NumPy rasters and preserves complex TIFF sample types through streamed
  GTiff/COG writes, updates, copies, CLI conversion and translation. Integer-complex copies preserve
  Int32 real and imaginary components exactly, including values above 2²⁴. Both native Raster and
  read-only rio APIs provide precise complex128 output, including big-endian dtypes and explicit
  output arrays. (#841)
- Terrio retains the transparency mask of a TIFF whose first image is reduced-resolution, including
  attached external overview pyramids. Mask-presence checks, standalone reads, resampling and sparse
  prefetch associate masks with each image's own reduced-resolution flag. COG conversion copies
  masks belonging to external overviews instead of regenerating them. (#842)
- Python warnings recorded by Terrio's Rust operations now point to the first Python caller outside
  Terrio, including direct binding calls and calls through pyogrio wrappers. Module-specific warning
  filters and Python's default once-per-location suppression consequently apply to the caller's
  code. (#843)
- CRS parameter exports now preserve polar stereographic standard parallels, Mercator variant B and
  Web Mercator definitions, supported named datums and explicit WKT datum shifts. Boolean flags
  serialize as bare switches and retain normalized boolean values and first-occurrence precedence,
  including a bare duplicate after an explicit false. Python transforms preserve explicit WKT bound
  operations. (#844)
- Inverse projections now refuse non-finite source coordinates before evaluating their formulas. A
  failed transform's infinity marker stays a failure when passed through a polar stereographic
  inverse instead of becoming an apparently valid point at the opposite pole. Finite distant
  coordinates remain valid, including inputs whose intermediate conversion to metres overflows
  before normalization. (#845)
- ZIP archives with duplicate member names now fail as invalid data instead of silently reading a
  later entry over an earlier dataset or workbook part. The policy applies to whole archives,
  `/vsizip/` members, byte buffers and the XLSX vector reader, including duplicate names outside the
  selected dataset. KMZ retains its existing refusal and diagnostic, and the optional GDAL backend
  cannot retry an ambiguous archive. (#846)
- Warped rasters now retain their values and validity across aligned output tiles, VRT read windows
  and memory chunks. Stable sampling is the default for every resampler and both kernel versions,
  including the default approximate transform. Explicit GDAL reproduction mode preserves the
  previous chunk-dependent behavior for reference comparisons. (#847)
- Terrio's pyogrio adapter now reads anonymous vector buffers using the core's format identifiers,
  opens ZIP archives containing a dataset beside ancillary files, and parses datetime fields on
  pandas 2 without changing process-wide warning filters. GeoParquet Arrow dataframe reads also
  retain geometry when GDAL has registered its WKB extension type. (#848)
- JPEG 2000 writes preserve supplied undefined, RGB and alpha roles without reordering stored
  component samples. File and Python/WASM byte exports preserve full affine grids, including rotated
  and south-up transforms. Images with neither a transform nor a CRS omit georeferencing; CRS-only
  images retain their existing unit-pixel grid, as requested in #714. Native PNG, JPEG and WebP
  copies also preserve a source's absent georeferencing. This absence hook is limited to those image
  writers and JP2; GeoTIFF and COG retain their existing CRS-only unit-grid behavior. (#849)
- Date-time fields read through the optional GDAL backend now retain milliseconds and explicit UTC
  zones. Zoned values keep their offsets, UTC is written as `Z`, and unknown/local zones remain
  unqualified instead of being confused with UTC. Path, byte, CLI and Python reads share the
  correction. (#850)
- **Breaking:** Vector byte output now matches its filename: GML returns a standalone XML document
  on native and WebAssembly builds, and native MapInfo output uses explicit `.mif.zip` or `.tab.zip`
  archives. This changes the previous native GML byte contract from an implicit ZIP archive to
  standalone XML; callers that unpacked GML bytes as ZIP must consume the XML document directly.
  Without the XSD, typed byte round trips such as Integer64, dates and booleans are no longer
  guaranteed. ZIP input labeled as a standalone GML, MIF or TAB document raises a filename error
  instead of producing an empty or malformed layer. (#851)
- Compound OGC EPSG URNs retain horizontal and vertical CRS components across Rust, CLI/MCP, Python,
  WebAssembly, GML and CityGML. GML preserves point and line heights when a compound CRS supplies
  the implicit coordinate dimension, while honoring explicit srsDimension overrides. Native GML
  refuses unsupported selected compound references and conflicting geometry CRSs within a layer.
  (#852)
- Shapefile reads now warn with the sidecar path and reason when an existing `.prj` cannot be read
  or decoded as UTF-8. For undecodable text, whole, range, streaming and archive byte reads keep the
  geometries and attributes, leave the CRS absent, and report the problem instead of silently
  treating the sidecar as missing. The WASM memory codec also diagnoses optional projection members
  that fail to read. Python stream opening also forwards native warnings through the existing
  caller-aware warning bridge. (#853)
- KML and KMZ layer names are now made unique across the complete dataset, so folders in the main
  document and linked documents can reuse names without hiding layers or blocking GeoPackage
  conversion. The existing ` (2)`, ` (3)` suffix rule runs once in main-document order followed by
  link order, keeping every layer selectable by name. ASCII case variants also collide, matching
  GeoPackage table naming, while original spelling is preserved. (#854)
- Vector feature ranges now apply once per selected layer across streamed readers, WebAssembly byte
  codecs, STAC vector assets and MVT directories or tiles. Bounded streams stop requesting feature
  batches once their limit is satisfied. JavaScript openVector accepts skipFeatures and maxFeatures,
  and in-memory readers consistently refuse OAPIF service options. (#857)
- Deflate GeoTIFF and COG writes at the default compression level now keep long matches across
  repeating categorical rows, producing compact outputs for classifications and masks. Levels 6–9
  add a bounded run-boundary probe; levels 1–5 retain their existing search and all levels preserve
  decoded samples. (#858)
- GeoTIFF and COG `DEFLATE` chunks of rasters made of uniform blocks are smaller at `ZLEVEL` 1 to 7:
  each search over a chunk's rows also examines the position one row back, after the hash chains and
  the periodic-run probe of #858, so rows that repeat the row above are coded as copies of whole
  rows. Pixel-interleaved RGB blocks, whose 3-byte pixels the probe does not take, were still 2.6
  times their 0.7.0 size (#712): at the default level, the issue's 37 × 53 blocks as RGB now take
  18,911 bytes, against 70,222 before and 27,206 in 0.7.0. Float32 blocks are 40 % smaller, Byte
  blocks, stripes and their COG 12.5 to 15 %, and noise keeps its size. (#861)
- Raster opens can enforce declared pixel-byte and band-count budgets through Rust, CLI/MCP, Python
  and JavaScript/WASM. GeoTIFF raster/window buffers, decoded chunks and streaming writer buffers
  are checked before allocation against usable memory where available. Native eager reads,
  metadata/lazy opens and info report unsupported TIFF sample layouts rather than guessing their
  type. Oversized requests return a resource error; Python exposes `ResourceLimitError` through both
  native and `terrio.rio` APIs. This changes oversized rio-window failures from RasterioIOError to a
  MemoryError subclass, so callers handling resource refusals must catch ResourceLimitError or
  MemoryError. (#862)
- A warp from a geographic source into a grid across the antimeridian now gives an output pixel
  across 180° the source inside it on both sides of the line, for `sum` and the area methods
  (`average`, `rms`, `mode`, `min`, `max`, `med`, `q1`, `q3`). Such a pixel was bounded by the box
  between its corners, which spans the source's whole width: `sum` added the whole band of source
  rows the pixel covers (574.5 in the issue's case, where the source inside the pixel adds up to
  1.04), and the area methods summarized that band on a source of every longitude (89.98 where the
  source holds 179.975 on both sides of 180°) and left the pixel empty on a source that ends at
  180°. (#870)
- `export-schema` reports the Z and M that a FlatGeobuf header declares, so an empty layer declared
  `PointZ` is reported as `PointZ` instead of `Point`. This holds for local files, remote files,
  members of local or remote zip archives, and bytes, including GDAL-written bytes, and for layers
  with no geometry type or CRS. Other drivers and datasets already held in memory keep the feature
  scan. With a driver allow-list, opening a remote zip member whose name points only to disallowed
  drivers is now refused without requesting the archive. For Rust callers, `FlatGeobufInfo` gains
  the public fields `has_z` and `has_m`, so code that builds it with a struct literal must set them.
  (#880)
- Engineering CRS definitions using LOCAL_CS, ENGCRS or ENGINEERINGCRS and vertical definitions
  using VERTICALCRS now parse through the normal WKT reader across Rust, CLI/MCP, Python and
  JavaScript. Vertical CRS identity follows the outer CRS identifier instead of incorrectly treating
  a datum or unit identifier as the coordinate system. (#892)
- On glibc Linux, Shapefile whole-file reads now build DBF record vectors, strings and dates on the
  calling thread, allowing a host to reuse that storage after dropping a dataset. This reduces the
  peak of a subsequent allocation-heavy step on Linux/glibc without changing the host's allocator
  settings. DBF decoding runs serially, which trades read throughput for memory reuse. (#894)
- CRS definition-file arguments now read regular files only, including symlinks to regular files,
  and refuse pipes and devices without reading them. Native MCP tool processes confine datum/geoid
  grids to the host's effective search directories, so a client-supplied CRS cannot name a grid
  through an absolute or dot-relative path. Ordinary direct CLI and library grid-path behavior is
  preserved. (#895)
- GeoPackage and FlatGeobuf readers now reject stored text that is not a CRS definition with a
  warning, matching Shapefile behavior. FlatGeobuf silently discards malformed redundant text when a
  declared EPSG code already supplies the CRS. Python GeoPandas and Arrow exports warn and omit a
  retained but unparseable CRS instead of failing the whole layer; geometries, attributes and the
  original layer definition are preserved. Valid custom, engineering, dynamic and WKT2-only
  definitions remain usable, including dynamic frame reference epochs. Static non-EPSG authority
  strings and stored WKT are normalized to WKT1_GDAL for GeoPandas, matching pyogrio; this can
  change the CRS representation and authority identification. Dynamic and WKT2-only definitions
  retain their original representation. (#901)
- Fix transformed bounds for projected boxes containing an interior pole: geographic output now
  includes the exact pole latitude and the full longitude range. Rust callers, raster information,
  processing operations, and Python's rasterio and xarray interfaces share the same implementation,
  with 21 interior edge points by default and an explicit densification method for callers that need
  another count. The Rust default changes from 21 to 23 samples per edge including endpoints,
  matching Python's existing 21 interior points. (#908)
- Under the chunk-dependent warp policy (`TERRIO_WARP_GRID=GDAL`, `grid_invariant=False`, `terrio
  warp --grid-invariant false`), a warp into a grid that holds a pole now writes the polar cap, and
  a grid whose edge passes near a pole is written up to that edge. Each chunk's source window was
  bounded by points sampled along the chunk's edges, which pass far from a pole inside the chunk and
  can miss the pixels nearest a pole just outside it. So every resampling method but `sum` left the
  cap unwritten: by nearest neighbour, 67,752 of the 136,192 pixels that a 90-30° N source covers in
  NSIDC's 25 km EPSG:3413 grid, and all 55,512 that a 60-90° S source covers in EPSG:3976. In a
  chunk that holds a pole or lies near one, values the policy wrote before can change too, as its
  window now reaches further: near the window's former edge, and, where the chunk holds the pole,
  anywhere in it by bilinear, cubic, cubic spline and Lanczos, which by default take their
  horizontal scale from the window's width. The default policy is unchanged. (#917)
- Python operations that emit warnings now succeed when invoked directly by `atexit` or `_thread`
  callbacks without a Python caller frame. Their warnings use `sys:1`, while ordinary calls retain
  caller attribution and module-specific filtering. (#918)
- Python Arrow exports of `terrio.open_stream()` now share layer exports' optional CRS validation.
  With working pyproj, an unusable retained definition warns once and is omitted from GeoArrow
  metadata, so GeoPandas can read the geometries and attributes. Valid definitions and usable stored
  WKT fallbacks remain available, while the original layer and stream CRS are preserved. (#919)
- `terrio.pyogrio.read_dataframe` now consistently treats naive timestamps as UTC when a field mixes
  naive and timezone-aware values and uses the default UTC conversion. On pandas 2, a naive
  `2024-02-01T12:00:00` following a `+01:00` timestamp previously became `11:00 UTC`; it now remains
  `12:00 UTC` in either row order. (#920)
- Writing a layer to a `.tsv` filename now defaults to tabs across whole-file writes, streamed
  conversions and native/WebAssembly byte exports. These files read back with their original fields
  and geometries instead of one combined text column. Explicit CSV separator options still take
  precedence, and `.csv` keeps its comma default. (#922)
- GeoJSON exports now name retained ESRI and IAU_2015 CRSs alongside EPSG CRSs, keeping coordinates
  in their original CRS. A retained definition that cannot be named, such as an unnamed custom
  projection or engineering grid, is refused with guidance to reproject to WGS 84 or use a format
  that stores the definition. This prevents unchanged projected coordinates from silently reading
  back as WGS 84. (#923)
- GeoTIFF and COG now preserve full engineering CRS definitions through Rust, Python and WebAssembly
  writes and reads, including LOCAL_CS, ENGCRS and ENGINEERINGCRS definitions with EPSG:5800
  identifiers. Local grid coordinates remain local, and attempts to warp them to an Earth CRS fail
  with a CRS error. Readers also retain supplied PE/sidecar WKT ahead of a registered EPSG summary,
  preserving the complete definition for existing files as well as engineering grids. (#924)
- Standalone WebP writes now reject malformed QUALITY values, including empty strings, arbitrary
  words and numbers with trailing text, instead of silently encoding at quality zero. Complete
  numeric values from 0 to 100, decimal values, surrounding whitespace and the historical NaN
  default of 75 keep working. (#925)
- MIF reads now reject wrong-format content and missing Version, Columns or Data declarations with
  an InvalidData error that identifies MIF. Valid headers with no objects still open as empty layers
  with their declared fields, including zero-column headers. The fix applies to standalone paths,
  byte inputs, ZIP members and WebAssembly. (#926)
- Rio coordinate and geometry transforms now process mixed-validity coordinates in one native batch,
  retaining valid results and setting failed points to infinity. A single missing or invalid
  coordinate no longer sends the entire batch through one native call per point. (#927)
- The file browser of `terrio ui` can now reach every drive on Windows: **Up** from the root of a
  drive (`C:`) lists the drives, and choosing one opens its root. Before, **Up** was disabled at a
  drive's root, so a folder on `D:` could only be entered by typing its path. (#928)
- Pyogrio now reads KMZ, XLSX, newline-delimited GeoJSON and DXF buffers through the same format
  readers as named files. KMZ buffer layer listings retain linked layers, and named file objects
  retain their filename extensions, allowing CSV streams to open without guessing that arbitrary
  unsigned bytes are CSV. (#929)
- terrio.rio now returns TIFF BLOCK_OFFSET_x_y and BLOCK_SIZE_x_y metadata instead of None for
  GeoTIFF tiles and strips. Queries support base images, internal and external overviews, planar or
  pixel interleaving, complex bands and MemoryFile sources. Missing items return None, stored zero
  offsets/counts return '0', and real metadata or I/O errors propagate. (#930)
- Global geographic rasters now sample every longitude regardless of whether their stored grid
  starts at 0° or 180° W. Point kernels fill the +180° meridian, interpolation uses neighbors across
  the stored cut, and area methods include both sides of a footprint crossing that cut. A pixel
  covering 0.1° west and 0.4° east of zero now gives the expected sum of 1.8 or average of 3.6 for
  the reported field. (#933)
- Configuration options set in an inner `terrio.rio.Env` now override outer scopes and process
  environment values even when the settings use different aliases. For example,
  `Env(GDAL_DISABLE_READDIR_ON_OPEN="EMPTY_DIR")` now suppresses TIFF sidecars when the environment
  sets `TERRIO_DISABLE_READDIR_ON_OPEN=NO`. Scoped HTTP user-agent and retry aliases likewise
  control the actual requests. (#934)
- RegionWarp now returns typed empty results for zero-width or zero-height destinations instead of
  panicking with 'chunk size must be non-zero'. For Rust and Python, source_window now returns an
  empty window for every zero-sized region instead of planning a transform or returning None, and
  the private Python binding preserves the configured band count in empty output arrays. (#935)
- Shapefiles with dotted basenames now read and write their own SHP/SHX/DBF/PRJ/CPG components.
  Writing roads.v2.shp preserves neighboring roads.* files, and reading roads.v5.shp uses its own
  attributes, encoding and CRS. Explicit Shapefile output also preserves unknown dotted suffixes:
  roads.v2 becomes roads.v2.shp. Requested .SHP extension case is retained on case-sensitive
  filesystems. Converting to an alias of the source reads the input whole before writing, preserving
  its records. (#949)
- CSV and TSV reads now retain every repeated column under a distinct case-sensitive name instead of
  shifting values into another field. Self-conversion and append preserve original attributes and
  geometry when generated geometry columns collide with attribute names. (#951)
- JPEG 2000, Zarr and GeoPackage rasters now retain a stored CRS definition when its EPSG identifier
  is absent from Terrio's registry. Engineering CRS names, axes and units survive eager and lazy
  reads, and those local definitions continue to refuse reprojection to Earth CRSs. Canonical
  registered EPSG round trips and identifier fallback remain supported. When a file holds a
  different definition alongside a registered identifier, that stored definition is authoritative
  too. (#954)
- Standalone JPEG and MBTiles/PMTiles QUALITY options now require a complete finite number from 1 to
  100. Scientific notation is interpreted completely, so 1e2 means 100 and 7.5e1 means 75. Malformed
  text, NaN, infinities and out-of-range values are refused before replacing an existing output,
  instead of accepting a numeric prefix or silently clamping to another quality. (#955)
- Successful Python reads that record native warnings now retain their result during interpreter
  shutdown, even after Python disables imports. Late __del__ callbacks with default or ignored
  warnings no longer lose an opened dataset to ImportError from importing the warning helper. (#956)
- Polar output pixels with a corner exactly on the 180-degree meridian now use their local
  geographic footprint. Bilinear and cubic no longer average a whole source parallel, and sum no
  longer counts a world-wide strip for those pixels. UPS pixels whose corner is both the pole and
  the meridian retain the same sum as their mirror across the meridian. (#959)
- Missing local inputs to translate now report the input path followed by 'does not exist'.
  Unrecognized-format errors name the input once and retain the optional vector-reader hint. (#960)
- Two WKT 1 forms terrio cannot identify by code are read as PROJ reads them: a
  `PRIMEM["Paris",2.33722917]` in a CRS whose unit is grads is in degrees (it was read as grads,
  which put longitudes about 0.23° off), and ESRI's `Behrmann` projection, as in the EASE-Grid 2.0
  `.prj`, is cylindrical equal area, where it was refused. (#961)
- Chunk-dependent warps now retain covered pixels beside either pole when adjacent source-window
  samples cross the longitude cut. North-up and sheared polar grids no longer omit the meridian side
  of a full-turn geographic source merely because the sampled min/max bounds stop short of its
  stored edges. (#962)
- A window with zero width and a large height panicked with `capacity overflow` in the raw-raster
  reader. The row list was sized by `height * bands`, and the earlier size check multiplies width,
  height and bands, so it passes when the width is 0 whatever the height is. The raster was read
  through the shared raw path (`drivers/common.rs`). (#963)
- PNG, JPEG and GeoTIFF rasters now open by their signatures when their names supply no raster
  driver, through both whole-raster and rio entry points, locally and over HTTP. Unknown local files
  now report an unrecognized format without a generic fallback hint. This also removes that hint for
  formats the optional fallback could identify; the fallback option remains available explicitly.
  (#964)
- GeoParquet Arrow stream exports and terrio.pyogrio Arrow dataframe reads now warn and omit CRS
  declarations that the optional Python consumer parser rejects, preserving geometries, attributes
  and stored definitions. Valid declarations retain their original GeoArrow metadata, and
  environments without pyproj retain the stored metadata. (#965)
- Pyogrio reads named MBTiles and geometry-sequence buffers through their intended formats and
  retains their geometry types. Archives without dataset layers report a refusal naming the input.
  Anonymous SQLite buffers without a GeoPackage application id now require a .gpkg or .mbtiles
  filename, including previously accepted non-conformant GeoPackages. (#966)
- TopoJSON writers now name EPSG, ESRI and IAU_2015 coordinate systems using the GeoJSON authority
  rules and refuse retained definitions they cannot name. GeoJSON and TopoJSON readers reject
  unresolvable explicit CRS members, preserve explicit null as unknown, and no longer replace a
  TopoJSON reader's unknown CRS with WGS 84. (#967)
- GML exports now name EPSG, ESRI and IAU_2015 coordinate systems and refuse retained definitions
  they cannot name. CSV geometry exports warn when a known CRS will be omitted across Python, CLI
  and JavaScript writer entry points. (#968)
- Regional geographic rasters now contribute at equivalent longitude numberings during warps,
  including sources stored past 180 degrees east and adjacent regional tiles meeting at the
  meridian. Rounded near-global grids use their actual angular period, and true uncovered gaps
  remain nodata. (#972)
- CSV and TSV exports preserve their actual geometry when attributes use coordinate names such as
  lon/lat, x/y or easting/northing. Explicit GEOM_POSSIBLE_NAMES selections prefer valid WKT
  geometry and retain XY fallback for non-WKT columns. (#975)
- KML, GPX, OSM and GeoJSON sequence readers now refuse documents of the wrong kind instead of
  returning misleading empty layers. HTML error pages, cross-format XML, missing OSM headers and
  invalid sequence records produce document-specific errors across path, memory and streaming opens.
  (#976)
- Replacing a Shapefile removes superseded lowercase, uppercase and mixed-case component spellings,
  preventing an old PRJ file from assigning its CRS to new geometry. Filesystem readers also
  discover mixed-case DBF, PRJ and CPG sidecars. (#977)
- MapInfo MIF/MID, Shapefile DBF, FlatGeobuf, Parquet and Arrow imports retain every declared column
  when names repeat, preventing later values from shifting into the wrong fields or disappearing.
  Repeated names receive distinct case-sensitive suffixes while preserving original names, field
  order and metadata. (#978)
- Lossy WebP files and WebP-compressed GeoTIFF tiles now signal every skipped macroblock whose
  coefficient tokens are omitted. This prevents the decoder from losing token alignment and damaging
  the following blocks, including GeoTIFF's default lossy level of 75. Requested quality and exact
  alpha handling are preserved. (#979)
- Warping an unrotated geographic raster wider than one longitude turn now includes the uncovered
  portion of a second footprint placement for area resampling and exact `sum`, without counting
  duplicated longitudes twice. The 361-column example in #884 now returns 20 instead of 15. (#980)
- terrio-crs no longer enables serde_json's `preserve_order` feature. Cargo enables a dependency's
  features for the whole build, so every crate built with terrio-crs got insertion-ordered JSON
  objects, which changed the key order of their own JSON output (RustGIS's project files and command
  results, for example). `SpatialRef::to_projjson()` now writes PROJJSON's keys in PROJ's order
  itself, and its text is unchanged. (#994)
- Dropping a `Transformer` while its thread's locals are destroyed no longer aborts the process.
  This happens when a transformer is kept in a `thread_local!` cache and its thread exits. The drop
  reports the transformer's pending warnings, and terrio-crs's and terrio's warning lists are
  thread-locals that may already be gone by then. Reaching one with `LocalKey::with` panicked
  ("cannot access a Thread Local Storage value during or after destruction"), and a panic in a
  thread-local destructor aborts. Such a warning is now dropped, since nobody is left to take it.
  (#995)
- A latitude beyond a pole is no longer folded back to a valid place by a datum shift.
  `+proj=longlat +datum=OSGB36` to EPSG:4326 turned (10, 95) into (-169.98, 85.00), and a projected
  coordinate given as degrees, (451219.33, 5411550.2), into (139.33, 30.21). terrio now gives PROJ
  9.8.1's results: the point unchanged where PROJ falls back to its ballpark, and a refusal where a
  `+towgs84` shift is the only operation. (#996)
- Terrio now rejects unreadable PROJ-string values for parameters consumed by a CRS method, rather
  than silently substituting defaults. Angular values with an `r` suffix are read in radians,
  recognized linear and vertical units take precedence over explicit conversion factors, and
  nonpositive unit conversions and selected scale factors are rejected. In literal PROJ strings,
  unreadable `towgs84` lists, including a trailing comma, and lists with counts other than three or
  seven are rejected. (#997)
- `vsi sozip validate` and other diagnostics again redact credential-bearing query strings (`?sig=`,
  `token=`, `key=`, …) in locations without a URL scheme, such as `/vsiaz/container/blob?sig=…`;
  URLs keep having their whole query redacted. `CatalogInput::bytes` holding a VRT documents that it
  resolves no references outside a source map. (#998, #999)
- Diagnostics now redact a credential parameter that follows a URL-valued parameter in a schemeless
  location (`/vsiaz/c/b.tif?next=https://h/a&sig=…`), and recognize `api-key`, `x-api-key`,
  `apiKey`, `authorization`, `code` and `session` parameters; a Windows verbatim path (`\\?\C:\…`)
  is no longer read as having a query. A catalog source supplied as bytes that holds a VRT behind an
  XML declaration, under a name without `.vrt`, now resolves references only from the source map
  instead of reading host files. (#1000)
- Catalog VRT bytes are identified by content regardless of their supplied name, including XML
  declarations and `GDAL:`/`NETCDF:` prefixes. Reads and overwrite inventory both use the closed
  source-map opener, so unmapped references are refused before reading host files or opening
  destinations. Direct paths and already-open native handles retain filesystem lookup. (#1002,
  #1005)
- CRSs read from PROJJSON now report the EPSG or ESRI identity identified from their complete
  definition, matching the WKT reader. Projected geographic bases accept an omitted `type`, as
  allowed by PROJJSON v0.7. Python round trips of EPSG:4326 and EPSG:32633 retain their authority,
  string form and equality. Identified definitions now use registry datum operations and installed
  grids, as WKT does, so coordinates can change from the previous WKT-only PROJJSON path. (#1003)
- GeoParquet Arrow exports now preserve every repeated column's own values, types and metadata.
  Stream exports, `terrio.pyogrio.read_arrow` and `read_dataframe(use_arrow=True)` assign distinct
  top-level names before projection, so a file declaring `count, count, total` yields `count,
  count_2, total` with the original positional values, including when selecting `count_2` alone or
  filtering by bbox. (#1004)
- Archive refusals now name the caller's ZIP or explicit /vsizip/.../member instead of temporary
  extraction and buffer-storage paths. Pyogrio dataframe reads, metadata reads and layer listings
  consistently report no dataset found for unsupported archives, naming the original archive or
  buffer. Malformed datasets retain their parsing reason. Native diagnostics redact remote URL
  userinfo and hide extracted sidecar directories, and converted Python errors suppress private
  paths in displayed exception chains. Catalog-supplied VRT bytes remain confined to their source
  map even when long XML prologs place the root beyond the identification header. (#1006)
- GeoParquet metadata and dataframe reads retain their validated CRS after a registered Arrow
  geometry type consumes the standard extension metadata. In particular, loading GDAL's
  `geoarrow.wkb` type no longer changes a valid EPSG:4326 dataframe to `crs=None`. (#1007)
- GeoJSON and TopoJSON now refuse writes whose retained authority name Terrio cannot resolve,
  preventing output that its own readers reject. GML warns when writing an unresolved short
  authority name and when reading an unresolved simple `srsName`, while preserving features and
  coordinate values. (#1009)
- Failed native remote Zarr reads now cancel sibling HTTP response waits and retry delays, so a
  failed chunk can return its error while another server response is stalled. Nested shard reads
  inherit cancellation, and subsequent reads on the same dataset can succeed after the server
  recovers. (#1013)
- Native parallel range workers are now cancelled and joined before any fork copies the process. A
  fork from any thread can therefore give concurrent readers on other threads an I/O cancellation
  error; callers may retry after the fork. DNS and connection setup cannot be interrupted: a fork
  can wait for DNS completion (no Terrio-configured timeout) or the default 30-second connection
  timeout. (#1014)
- A projected CRS given by WKT now has the axes of its `AXIS` nodes, as GDAL 3.10 and PROJ 9.8.1
  read them in GIS order. WKT 1 ignored them: "Hartebeesthoek94 / Lo19" (Transverse Mercator,
  `AXIS["Y",WEST],AXIS["X",SOUTH]`) put (46246.675, 3752681.8425) at 19.5°E 33.9°N instead of 18.5°E
  33.9°S, 7,540 km away. WKT 2 always put the east-west axis first, so a south-west coordinate
  system had its coordinates swapped. WKT 2 Krovak (EPSG 9819) is now read too. Krovak WKT 1 without
  AXIS or Esri XScale/XYPlaneRotation parameters now defaults to south-west rather than east-north
  coordinates. PROJ-string export follows PROJ 9.8.1 even when coordinate-system axes are lost;
  retain WKT when those axes must round-trip. (#1015)
- Area resampling from unrotated geographic grids now uses local polygonal source footprints,
  keeping pole-corner pixels in the correct longitude sector and fixing the reported average/min/max
  mirror asymmetry. Average, min, max, mode, RMS and quantiles share the corrected geometry under
  both grid policies. Floating mode now lets a newly encountered value with greater overlap become
  the leader while preserving equal-weight source-order ties. (#1016)

## 0.8.0 (2026-11-08)

- `terrio.rio`'s `subdatasets`, and so `terrio.xarray`'s open, list a file's subdatasets from the
  raster already open instead of opening the file again. A remote store's metadata was fetched
  twice: opening a UTM zone of the OlmoEarth v1.3 embeddings Zarr store on source.coop with
  `xr.open_dataarray(..., engine="terrio")` took 5.2 to 6.0 s in 6 requests, and now takes
  3.2 s in 3. GeoPackage raster tables are still listed by `info`.
- `terrio translate` reads the bands of a window it copies pixel for pixel together, whichever
  bands they are. It used to read bands that are not the source's first ones in order one by one,
  as `gdal_translate`'s virtual dataset does, and without GDAL's block cache a Zarr chunk holding
  many bands was then fetched and decoded once per band. One year (128 bands) of a 192 x 192
  window of the TESSERA embeddings store on source.coop, its chunks holding 128 bands, read from
  Europe: a band alone took 4.8 to 7 s and about 4.4 MB, and the 128 bands were stopped
  unfinished after 2 minutes (about 560 MB at that rate). The 128 bands and their per-pixel scales
  now take a median 6.2 s (4.4 to 8.1 s, 5 runs), 6.5 MB in 21 requests, opening included.
- Opening a remote Zarr store requests its v2 consolidated metadata (`.zmetadata`) and its root
  `zarr.json` at once, and, in a Zarr v3 store, no longer looks for v2 documents (`.zarray`,
  `.zattrs`, `.zgroup`). The coordinate arrays that describe the band dimensions are read in
  parallel. Opening that TESSERA array went from 13 requests in a row to 4 round trips.
- A sharded Zarr array keeps the indexes of the shards it has read while it is open (up to 64 MB
  of entries), as zarrita does: a later window in the same shard fetches only its inner
  chunks, where it fetched the shard's index again first (256 KB and a round trip for a TESSERA
  shard of 128 x 128 inner chunks).
- A window of a sharded remote Zarr array coalesces nearby inner chunks with a
  1 MiB target, in parallel (a larger individual chunk is fetched whole), previously 16 MiB:
  a connection far from the server delivers
  a large range slowly; local stores keep reads of up to 16 MiB. Reading 34.5 MB of the TESSERA
  embeddings from Europe took a median 6.3 s instead of 10.0 s (8 runs each), and the 192 x 192
  window above 5.2 s instead of 6.4 s.
- A `sum` warp transforms the corners of each output pixel exactly, whatever the error threshold
  (`--et`, `et`, or `tolerance` in `terrio.rio`), which still bounds how the source window a
  chunk reads is found. The corners outline each source pixel's share of an output pixel.
  Interpolated within the threshold along runs of 512 corners, as before, they were off by up to
  0.09 source pixels on a 256 x 256 tile reprojected from UTM to Web Mercator at the source's
  resolution, and the tile's total was 5.2e-5 off the integral of the source over the tile;
  it is now within 1e-9 relative error. Source windows include every exact corner, including
  extrema between edge samples. Exact corners and bounds require additional transformation work;
  see `docs/testing.md` for measured costs and the intentional difference from GDAL's sum kernel.
  The other resamplings are unchanged.

- Python raster creation-option mappings reject conflicting names that differ only by case,
  including `Raster.write`, grouped netCDF output and streaming GeoTIFF/COG writers.

- A `WarpedVRT` read holds each source window it warps once: the warp reads the window where it
  is, with the GIL held, instead of copying it first (`RegionWarp::warp` takes the bands borrowed,
  a `RasterDataRef`, which a `&RasterData` converts to). The copy doubled what a read held: a
  256 x 256 `nearest` tile of a 16384 x 16384 UInt16 raster without overviews, whose blocks each
  warp half the raster, peaked at 702 MiB and now peaks at 456 MiB (2,237 and 1,469 MiB read as
  Float64, whose conversion still holds the window in both types). The pixels are the same. The
  window a read warps from is read-only; arrays given to the private `RegionWarp.warp` binding
  are read in place when C-contiguous and read-only, and copied first otherwise.

- HDF5 raster reads check declared raw and expanded pixel sizes before decoding whole datasets,
  refusing buffers beyond the address space or known usable-memory limit with a terminal resource
  error. Coexisting pixel buffers are checked together; hosts without memory discovery use a
  512 MiB combined pixel-buffer budget. This intentionally refuses previously readable
  datasets exceeding that budget on macOS, Windows and WASM; the refusal remains terminal
  even with GDAL enabled, so a fallback cannot bypass the allocation limit. HDF-EOS5 structure text is limited to 16 MiB before
  decoding, including fill-only files.
  This metadata cap applies to every HDF5 open, even when selecting an unrelated subdataset.

- Python and JavaScript `translate` read paths, lazy rasters and byte inputs by window and take an
  `overview` option (`AUTO` by default, `AUTO-n`, `NONE` or a level), as `terrio translate` and
  `gdal_translate -ovr` do. Resized outputs of rasters with overviews can therefore change: they
  are read from the overview GDAL picks for the output size, not full resolution; pass
  `overview="NONE"` for the previous result. Python `rasterize` and `vector_grid` take
  `tile_size` and `bigtiff`.

- `translate --overview AUTO-n` without `--outsize` or `--tr` keeps the full-resolution
  output size while reading the selected overview, as `gdal_translate` does. A 400 x 300
  source window now stays 400 x 300 instead of shrinking to the overview's resolution.
  `AUTO-0` is now equivalent to `AUTO` across all resampled reads, including Python and
  JavaScript readers, VRTs and translate, and permits the same whole-read fallbacks.

- `warp -r sum` without `--te` rounds the suggested output extent's size up, as gdalwarp does
  for a sum (`GDAL_SWO_ROUND_UP_SIZE`), so that the output covers the whole source. Without
  `--ts` or `--tr` this sets the output size; with `--ts` alone, the pixel size spans the
  rounded-up extent; with `--tr` alone, the extent the resolution divides. Rounded to the
  nearest, a 41 x 37 UTM raster reprojected to EPSG:4326 lost its last row and 0.4 % of its
  total. Sizes and geotransforms match GDAL 3.13.3 in all three cases; per-pixel values of a
  reprojected sum still differ from GDAL's.

- GML and WFS normalize northing-first projected authority identifiers to GIS XY, including
  EPSG:6708. Standalone layers with conflicting coordinate-axis declarations are now refused.
  Older Terrio GML files that wrote XY under northing-first EPSG URNs need their `srsName`
  changed to a short `EPSG:` name before reading. Unknown EPSG codes are written with short
  names and XY coordinates, preserving coordinates without reconstructing a custom CRS (#681).

- `ui` and `view` open the browser through a private HTML redirect file, keeping the session
  token out of process arguments. If a sandboxed browser cannot read the file, paste the
  printed address manually or use `--no-open`.

- Bilinear, cubic, cubic spline and Lanczos reads of VRT and mosaic sources with nodata
  average each source row over its valid pixels, then the rows over the valid ones, as GDAL's
  `RasterIOResampled` does, rather than all valid weights at once. For 8- and 16-bit and
  Float32 sources, with or without nodata, these reads also round the result to `float`, GDAL's
  work type. Next to a nodata pixel, a bilinear value could differ from GDAL's by 20. Reads of
  GDAL-built VRTs now agree with GDAL 3.13.3 on the conformance DEM within an absolute 1e-5
  (the registered tolerance; the runs were exact). Known differences remain: a valid 8-bit
  cubic or Lanczos result clamped onto the nodata value is not moved off it as GDAL does, and a
  cubic or Lanczos mosaic written directly to a file at 2.8x upsampling differs from GDAL's VRT
  read next to some isolated nodata pixels (under 0.1 % of them).

- Rasterize initializes uncovered pixels to the specified nodata value unless explicit
  initialization values are given. This follows GDAL's GeoTIFF behavior for all Terrio
  output formats and in-memory rasters, so uncovered pixels remain invalid by default.
  This changes existing `--add --a-nodata` calls that omitted `--init`. Integer nodata values
  must be representable in the output type; finite Float32 nodata must be within its range.
  Additive burns start
  from the background (nodata -1 plus burn 7 yields 6); use explicit zero initialization
  to accumulate from zero.
  The CLI catalog is now version 0.1.2 to describe this initialization default accurately.

- The `--json-usage` catalog (`schema_version` 0.1.1) records whether each argument is
  `repeatable` (clap Append/Count) and lists its `conflicts_with` arguments in both directions,
  including members of exclusive argument groups. A CI step requires a newer `schema_version`
  whenever the catalog digest changes relative to the pull request's base.

- JavaScript's `openUrl` reads remote Zarr stores (v2 and v3, sharded or not) by window, as
  `terrio` reads them natively: `openUrl(store, { format: "Zarr", array: "embeddings" })` (or a
  URL ending in `.zarr`) opens the array as a raster, fetching its metadata documents, and a
  window fetches the shard indexes and chunks it needs. `LazyRaster::from_zarr_objects` and
  `terrio::sparse::SparseObjects` read a store whose objects the caller fetches, as
  `LazyRaster::from_sparse` and `SparseFile` read one file. 128 bands of a 192 x 192 window of the
  TESSERA embeddings read in a median 3.9 s in Chrome from Europe (3 runs, 19 requests, 5 MB),
  where the TESSERA Zarr Explorer (zarrita) took 9.0 s.

- Python raster operations accept format-specific `options` dictionaries when writing a
  destination, as `Raster.write` and CLI `--co` do. Creation options also reach streamed
  terrain/warp/pansharpen outputs, mask-writing paths, palette operations and `create_raster`.
  In `calc`, `options` is now the output-options keyword; rename any raster input called `options`.
  Virtual VRT outputs reject creation-option mappings in warp, mosaic, color-relief and
  pansharpen; direct XML outputs no longer silently discard them.

- Calc disambiguates `-f` between the output format and a referenced `f` input, and preserves
  literal arguments and fixed-arity option values. Translate handles zero- or two-value
  `--scale` options before input/output paths without consuming the paths as scale values.

- Translate's lazy-open and whole-read fallback policy now lives in the Rust core and is shared
  by the CLI, Python path inputs and JavaScript byte inputs. Terminal opening errors and
  overview refusals remain consistent; lazy destinations retain streaming writes.
  Overview refusal diagnostics now use shared wording and quote the input name across the
  CLI and bindings; callers should not match the previous surface-specific message text.
  Whole-read fallback for bytes remains TIFF-only: GDAL-only non-TIFF files may translate
  by path but fail from bytes.

- `rio stack --co KEY=VALUE` now applies creation options to the output instead of silently
  discarding them.

- Remote STAC, STACIT and STACTA documents require
  `TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS=YES` to select assets using configured cloud credentials
  or cross-origin custom HTTP headers. Checks include declared assets during metadata reads and
  concrete deferred tile opens, nested native sources and cached readers after settings change.
  Export and overview reads enforce the same policy, including parallel tile workers. Asset
  checks use the final response origin after redirects. Actual clients check resolved credentials
  before requests; cached parts retain consistent provenance. Layer listing rejects raster pointers
  from metadata, without reading their pixels or traversing catalog children.
  Native public unsigned cloud reads remain supported, including S3 with
  `AWS_NO_SIGN_REQUEST=YES`. GDAL asset reads selected by remote documents always require the
  opt-in because GDAL can follow nested sources and use additional credentials. Named STAC,
  STACIT and STACTA documents, local or remote, are not retried through GDAL after any native error.
  STACTA also preserves invalid-argument and resource refusals instead of treating them as
  missing tiles or metadata-only container fallbacks, including for local items. Remote STAC
  errors that could otherwise trigger pointer fallback become `InvalidArgument` with the redacted
  native cause. Malformed remote JSON containing a STAC marker is conservatively terminal.

- Public `build_vrt` and same-CRS mosaic entry points reject unselected mixed band counts and
  target extents intersecting no source. These strict checks deliberately differ from GDAL
  `gdalbuildvrt`; calc retains zero/nodata-filled alignment outside its input extents.

- Datum-grid hierarchy uses the first duplicate parent name and nests unparented subgrids under
  the first containing extent. Existing ambiguous grid files can select a different datum-shift
  grid. Lazy TIFF reads require malformed IFD chains to be repaired or rewritten before opening.

- `terrio.rio.coords.disjoint_bounds` rejects opposite nondegenerate orientations in either
  argument order; zero-height bounds remain boundary lines. Calc window alignment retains
  blank nodata/zero-filled inputs outside the window rather than rejecting the calculation.

- JavaScript `listUrl` rejects invalid `depth` values, including strings and `Infinity`;
  omit `depth` or pass `null` for unlimited traversal. Native lazy TIFF opens now reject unreadable or
  malformed directory/tag tables discovered during mask scanning, including files without masks,
  instead of silently treating them as maskless.
  Only tags relevant to image layout and masks are decoded; unrelated private tags are skipped.

- Whole-file Shapefile reads, streaming reads and conversions omit deleted DBF records,
  preserving the physical feature IDs of live records.

- Shapefile `skip_features` and `max_features` count live rows: deleted DBF records are passed
  over and count toward neither bound, while FIDs still number physical slots. pyogrio's
  `skip_features` (and GDAL's fast seek) can count deleted slots instead, so `terrio.pyogrio`
  pages a Shapefile with deleted rows differently from pyogrio. Files without deleted rows
  page the same in both.

- Native FlatGeobuf readers reject incomplete records, mismatched nonzero feature counts and
  invalid coordinate dimensions/part bounds. GDAL-enabled eager reads retain GDAL fallback
  admission behavior; native range and stream checks apply in either build.

- Python's `Raster.read_resampled`, `read_resampled_masks` and `read_resampled_with_masks`, and
  JavaScript's `readResampled`, `readResampledMasks` and `readResampledWithMasks` (on `Dataset`
  and, as promises, on `openUrl`'s `RemoteDataset`), read a window of some bands into an output
  of another size as GDAL's `RasterIO` reads it, through
  `LazyRaster::read_resampled`: from the overview it chooses or the level `overview` names
  (`AUTO`, `AUTO-n`, `NONE` or a number, as `gdal_translate -ovr`), with fractional windows, so a
  remote COG read into a small output fetches only an overview's tiles (#429).
- `terrio.rio` reads `out_shape` reads of GeoTIFFs and other rasters read by window through that
  core read (nearest, bilinear, cubic, cubic spline, Lanczos, average, RMS and mode; Gaussian,
  paletted and complex bands, datasets opened with `overview_level` and written datasets keep
  their own path), and resamples a per-dataset mask from the mask's own overviews (#429).
- Changed default: resampled reads (`LazyRaster::read_resampled`, `terrio translate --outsize`
  and `--tr`) with the convolution kernels (bilinear, cubic, cubic spline and Lanczos) sum the NaN
  values of masked floating-point chunks, as GDAL 3.12 does, so an output pixel whose footprint
  holds one is NaN. Average, RMS, Gaussian, mode and nearest reads are unaffected. In 0.7.0
  the convolution kernels always skipped them, as GDAL 3.13 does. `TERRIO_GDAL_COMPAT=3.13` restores that, as for
  the other `RasterIO` kernels.
- The registry CRSs terrio resolves can be listed, for searchable CRS pickers, without GDAL,
  network access or a PROJ installation (#613): `terrio::crs::list_crs` (`terrio_crs::list_crs`),
  `terrio.list_crs` in Python, `listCrs` in JavaScript and `terrio list-crs` (also an MCP tool),
  printing as `projinfo --list-crs` does. Each entry has its authority and code, name, kind,
  deprecation, area of use and its bounding box, projection method and celestial body, as GDAL's
  `OSRGetCRSInfoListFromDatabase` gives them; queries filter by authority, kind, deprecation and
  words of the name or code (`Albers` and `3577` both find EPSG:3577). The list holds 7,681 EPSG
  CRSs (EPSG v12.029, `terrio::crs::EPSG_VERSION`), 2,519 ESRI CRSs and 2,201 IAU_2015 CRSs from
  PROJ 9.8.1's database (`scripts/gen_crs_catalog.py`, 160 KB compressed), each one a code
  `SpatialRef::parse` resolves; the conformance suite `crs-list` finds every entry identical to
  GDAL 3.13.2's.
- A netCDF snapshot (`terrio mdconvert`, `Dataset.write`) writes a netCDF-4 compound attribute
  as a compound, as GDAL 3.13.3's `gdalmdimtranslate -of netCDF` does (#565): `station_t
  z:station = {7, 12.5}` stays `station_t z:station = {7, 12.5}` where it became the text
  `{"id":7,"elevation":12.5}`. The type is committed under its source name, nested compound
  types too, with enum fields as their base integer type and char fields as unsigned bytes; an
  enum attribute is written as its base type (`z:flag = 1b`, where it was a 64-bit integer).
  `ncdump -h` prints the same types and attributes as for GDAL's copy. Zarr object attributes are
  still written as JSON text.
- A netCDF snapshot now refuses an attribute whose message exceeds the 64 KiB an HDF5 object
  header message can hold, such as a long `history` text, with an error naming it. The writer
  used to truncate the message's 16-bit size and write a file that readers reject. A link name
  over 255 bytes is now written with a two-byte length instead of a truncated one.
- KMZ archives are read within limits (#579). Their main document and the layer documents it
  links to may take 512 MiB of decompressed text together (`TERRIO_KMZ_MAX_SIZE` changes it),
  and the archive is checked against `TERRIO_ZIP_MAX_ENTRIES`, `TERRIO_ZIP_MAX_RATIO` and
  `TERRIO_ZIP_MAX_SIZE` as `/vsizip/` checks it, so a 1 MiB KMZ whose `doc.kml` inflates to 1 GiB
  is refused at once instead of taking 2 GiB of memory. A KMZ file is read from its directory and
  the members needed rather than loaded whole. The same archive limits apply to zip archives
  opened from memory and to the `TERRIO_WBVECTOR_FALLBACK` KMZ read. A style document that breaks
  these limits now refuses the whole archive; a style document that cannot be read, or that takes
  the style budget past its size, still leaves its links as URLs.
- A KMZ document that `doc.kml` links to several times is read, counted toward
  `TERRIO_KMZ_MAX_SIZE` and parsed once, and emits its existing layers once. Document and
  folder names are kept; the first link supplies the default name for an unnamed root. A
  link to `doc.kml` itself adds no layer. Each link used to read the document again and add a
  layer with the same name: 100,000 links to one document, in a 25 KB archive, gave 100,000
  identical layers and took 702 MiB. Linked documents are also found without scanning the
  archive's names for each link, a scan that made 99,999 links to distinct documents take 25 s.
- A remote read whose tiles span more than half the HTTP block cache's blocks
  (`TERRIO_HTTP_CACHE_SIZE`, 64 MiB by default) fetches them in batches of at most half the cache
  as it decodes them: each byte once when the tiles are decoded in file order, and at most one
  batch again otherwise. Before, it fetched them all in one request, evicted most of them before
  decoding, and fetched them again a block per request. `terrio convert` of a remote 8192 x 8192
  4-band COG (425.8 MB) with 50 ms of latency per request: 210.7 s, 4,099 requests and 851.7 MB ->
  3.1 s, 14 requests and 425.8 MB, pixels identical. Reads whose tiles span at most half the
  cache's blocks make the same requests as before.
- With `TERRIO_WBVECTOR_FALLBACK=YES`, a zip archive named for no driver is read by the KMZ
  driver, as the same archive named `.kmz` is, so the layer documents its `doc.kml` links to with
  `NetworkLink` are read (#580). A KMZ that terrio wrote, which keeps each layer in its own
  document under `layers/`, opened as one empty layer; it now gives its layers with their
  features. The fallback's KMZ dataset has the KMZ driver's layer names, fields and style table,
  and `KMZ` as its driver instead of `GeoJSON`.
- Lazy `translate` (`translate_lazy`, `translate_lazy_to_file` and the CLI's `translate`) and
  reads by window (`LazyRaster::read_resampled`) copy pixels fewer times, as do GeoTIFFs other
  than COGs written in rows (`GeoTiffWriter::write_rows`, which streamed GeoTIFF outputs use)
  when the rows given end a block row or the raster, with byte-identical results. Translating a
  14412 x 14412 float32 Deflate GeoTIFF to an uncompressed GeoTIFF on one CPU takes 67% fewer
  page faults. `GeoTiffWriter::write_rows` refuses rows of another type, even none, before taking
  their mask rows, which a refused call left queued. Once a block row of a GeoTIFF other than a
  COG fails to be written, the writer refuses more rows and `finish`, which could write a file
  missing it.
- External overviews are built, refreshed and deleted beside a read-only GeoTIFF, as
  `gdaladdo -ro` builds them (#612): `add_overviews`, `refresh_overviews` and `delete_overviews`
  with `external` (and `terrio overviews --external`) write only the `.ovr` sidecar and no longer
  refuse a file that cannot be written. Internal overviews still need a writable file.
- `add_overviews_with_progress` (Rust) and `add_overviews(..., progress=callback)` (Python) report
  the fraction of the overviews computed, from 0 to 1 and never decreasing, to a callback that can
  cancel (#612). A cancellation returns `Error::Cancelled` (Python
  `terrio.errors.CancelledError`) and changes no file: an existing `.ovr` stays as it was.
- `terrio tile` (Python `terrio.raster_tiles`, JavaScript `rasterTiles`) builds each lower-zoom
  tile from the four tiles below it, as GDAL does, instead of rendering it from the source (#574).
  Tiles are generated depth first, with at most four tiles per zoom level in memory, and every
  source window is the size of one maximum-zoom tile (except when `--resume` rebuilds a missing
  parent from the source, as it does for GeoTIFF tiles), so a VRT mosaic without overviews tiles from
  zoom 0: a 12000 x 12000 EPSG:4326 VRT of 36 GeoTIFFs, which failed with "the source tile window
  exceeds the pixel-buffer budget", now gives its 5390 WebMercatorQuad tiles of zooms 0 to 14.
  With nearest resampling the pyramid equals GDAL 3.13.3's (a raster grid and six reprojected
  WebMercatorQuad zooms); with bilinear, lower zooms differ from GDAL's by a few levels on some
  pixels. This changes the default output of lower zooms with interpolating kernels (bilinear,
  cubic, etc.), which are now resampled from the 8-bit or typed tiles below them;
  `--overview-source source` (`overview_source`, `overviewSource`) keeps the previous rendering
  from the source. `--resume` can rebuild a missing parent from the existing PNG or WebP tiles
  below it; with GeoTIFF tiles or `--no-alpha`, it renders the parent from the source instead,
  which can exceed the source-window budget.
- `terrio tile --format WEBP` writes lossless WebP directory tiles (gray tiles as RGB), equal in
  pixels to the PNG tiles; Leaflet and OpenLayers viewers accept them.
- Zonal statistics that keep values (median, quantiles, mode, minority, variety) count the values of
  a zone of an 8- or 16-bit integer band with at least as many pixels as the type has values (256 or
  65,536) in a histogram (2 or 512 KiB) rather than holding and sorting them; values it does not
  count (-0, fractions, values outside the type's range) are still listed. Without `fractional`, a
  zone whose listed values, 256 or more, are all integers from -32,768 to 65,535 (other than -0),
  whatever the band's type, is sorted by radix. The bands of 8- and 16-bit rasters are then usually
  reduced together rather than one per pass. The median of each of 10 UInt16 bands (10980 x 10980,
  DEFLATE, 32 threads) over one zone covering the tile takes 4.9 s, 10.7 s of CPU and 1.06 GB, down
  from 24.1 s, 70 s and 2.88 GB (0.7.0: 47.8 s, 47 s and 5.34 GB); over 10,000 fields of about 5,000
  pixels, 2.1 s, 20 s of CPU and 1.0 GB, down from 2.3 s, 25 s and 1.03 GB (0.7.0: 18.6 s, 41 s and
  2.58 GB). Without `fractional`, results are unchanged. With it, a zone counted in a histogram sums
  its coverages in another order, so their rounding can change its quantiles in the last digits, or
  which of two values whose coverage sums tie within rounding is its mode or minority; on both
  benchmarks, with mode, minority, quantiles and variety, it changed no value and outputs are byte
  for byte the same.
- GeoTIFF and COG writers compress Deflate chunks with a pure-Rust port of libdeflate 1.26's
  level 6 compressor, in place of zlib-rs: the level GDAL uses for them, and the library it uses
  when built with libdeflate. The chunks are libdeflate's, byte for byte: every 512 x 512 tile of
  six rasters (float32 DEM, int16 classes, two Sentinel-2 uint16 bands, float32 reflectance and
  NDVI), 1,616 tiles, compared equal outside the test suite, whose tests check round trips and libdeflate's output for four inputs. On one core, the DEM's 165 tiles compress in 1.36 s, where zlib-rs took 2.6 s and
  libdeflate 1.65 s (a Sentinel-2 band: 1.98 / 3.6 / 2.24 s), to 136.46 MB, as libdeflate's,
  where zlib-rs's took 136.09 MB. Writing the 5610 x 7533 DEM as a Deflate COG takes 2.75 s of
  CPU, down from 3.7 s (rioxarray: 2.95 s); its pixels and overviews equal GDAL's, and its size
  is within 0.005% of GDAL's. The port is MIT-licensed and credited in `NOTICE` and
  `docs/acknowledgements.md`.
- Raster writers write over an existing file in place, where they truncated it first and waited for
  the kernel to write its old pages back: GeoTIFF and COG (whole, streamed and built from
  overviews), EHdr, ENVI, ERS, AAIGrid, SAGA, WebP, GSBG, GeoPackage, netCDF, JPEG 2000,
  PNG, JPEG and RST, with their `.hdr`, ENVI and ERS headers, `.sgrd`, `.rdc` and `.wld` files
  (the other writers are still truncated, among them `.prj` and `.aux.xml` sidecars, XYZ, HGT, VRT,
  GRIB2, MBTiles, PMTiles, Zarr, the formats wbraster writes and those written through GDAL; on
  Windows the in-place writers still truncate the file when they open it, so a file another
  process maps is refused unchanged). The file
  stays the same file: a symlink is written through, it keeps its permissions, and its hard links
  and readers holding it open see the new content; a shorter output drops the old tail. The file's
  first 16 bytes, where formats with a signature put it, are zeroed at once and written last, and
  the header of a headerless data file (EHdr, ENVI, ERS, SAGA, RST) is emptied before the data is
  written, so a write interrupted partway (the process killed, the disk full) leaves no such file
  that opens as a raster of old and new bytes (the ENVI writer writes its header over a
  `name.ext.hdr` already there, which the reader prefers to `name.hdr`), and one
  that fails with an error leaves it empty; one that fails before the file is opened (a
  whole-raster encoding error, a data file or header sidecar it cannot open)
  leaves it as it was, and a sidecar failing after its data file is finished leaves the new data.
  A path that is not a regular file (a device such as `/dev/null`, a FIFO) is written as
  before, without truncation. Rewriting a 170 MB GeoTIFF eight times takes a steady 0.22 s each,
  where truncating took 0.07 to 0.8 s with stalls; a 170 MB Float32 raster written eight times over
  the same path takes 0.10 to 0.11 s per write as EHdr (was 0.15 to 0.16 s), 0.11 to 0.12 s as ENVI
  (0.15 to 0.76 s), 0.10 to 0.11 s as SAGA (0.15 to 0.39 s) and 0.25 s as RST (0.30 to 0.67 s). A
  slope file-to-file benchmark takes 0.53 s, where it took 1.01 s (`gdaldem`: 0.90 s).
- Code-only raster CRSs now export terrio's registry WKT, preserving the EPSG authority and
  datum identity (#610). This corrects false northing in GDA94 MGA zones, US survey-foot State
  Plane definitions and Web Mercator's spherical model. Explicit WKT stored in a file is kept.
- Python operations given a `terrio.Raster` held in memory share it instead of copying it; the
  `mask=` raster of `footprint` and `polygonize`, the rasters of the point-cloud functions and
  the rasters written as netCDF groups are still copied. An operation does not change
  a raster in memory, so the sharing is not visible. On a large DEM in memory, one thread, with
  nodata / without: TPI takes 0.068 / 0.034 s (was 0.086 / 0.052 s), slope 0.192 / 0.153 s
  (0.212 / 0.172 s), hillshade 0.128 / 0.092 s (0.146 / 0.111 s), with the same outputs.
- On Linux, the Python extension's allocator advises buffers of 4 MiB or more to use transparent
  huge pages (`madvise(MADV_HUGEPAGE)`), as NumPy does for its arrays; under THP's `madvise`
  mode a raster buffer otherwise takes a page fault every 4 KiB on first write. The `terrio`
  command a wheel installs runs in the extension and so advises too; other platforms, the Rust
  crate, the `terrio-cli` binary and WebAssembly are unchanged. For a 170 MB float32 raster, one
  thread: `Raster.from_array` 0.052 -> 0.020 s, `read()` 0.050 -> 0.021 s, `terrio.dem` slope
  0.27 -> 0.20 s. The allocator ignores the null pointer openjp2 0.6 deallocates when decoding
  JPEG 2000, as `free` does.
- `terrio.rio.features.rasterize` burns shapes that all take one value (`geometry_mask`,
  `default_value`, and the touched pixels of `MergeAlg.add`) as a byte coverage, not as an Int64
  raster of feature numbers gathered back into values: the same pixels with an eighth of the
  memory. On the 5610 x 7533 DEM, one thread, `terrio.xarray` masking with 2,000 polygons takes
  0.32 s (was 0.53 s) and cropping to a 2,000-vertex polygon 0.29 s (was 0.59 s).
- `clip` in `terrio.xarray` (DataArrays and Datasets) and `terrio.rio.features.geometry_mask`
  take a `terrio.Layer`, burnt without a round trip through GeoJSON on north-up grids in memory
  (other grids, `from_disk=True` and a CRS-less Layer reprojected from `crs=` still go through
  GeoJSON), with the pixels of the GeoJSON path for valid geometries (a polygon ring of fewer
  than four positions, which the GeoJSON path skips, is burnt closed). `clip` reprojects the
  Layer from its own CRS, or from `crs=` when it has none; a `crs=` differing from the Layer's
  own CRS raises `ValueError`. Masking the 5610 x 7533 DEM with 2,000 polygons from a
  GeoDataFrame, one thread: 0.32 -> 0.14 s.
- `terrio.rio.windows.get_data_window` reduces each axis instead of listing every valid pixel,
  with the same windows: `.terrio.clip` of the 5610 x 7533 DEM to one polygon takes 0.13 s, where
  it took 0.247 s (rioxarray: 0.21 s).
- `terrio dem` (Python `terrio.dem`, JavaScript `dem`) computes most of its 3×3 products a row at a
  time, with AVX2 where the CPU has it, and most rows holding nodata no longer fall back to one
  pixel at a time. Some products take their arctangents from fdlibm (credited in `NOTICE`,
  `LICENSES/SunPro.txt` and the acknowledgements) and recompute with the platform's functions any
  pixel whose result could round differently. Outputs are bit-identical to the previous build (144
  products and options on four DEMs: Float32 and Int16, with and without nodata), and slope (with
  and without `compute_edges`) and hillshade equal gdaldem 3.8.4's on all 42,260,130 pixels. Slope
  on a 5610 x 7533 Float32 DEM, one thread: 1.45 -> 0.27 s.
- `terrio neighbors` (`focal`; Python `terrio.neighbors`, JavaScript `neighbors`) and VRT
  `KernelFilteredSource` reads compute focal statistics and convolutions a row at a time (medians up
  to 24 taps, modes up to 121), with AVX2 where the CPU has it, and the per-pixel median selects
  instead of sorting. Values are unchanged: `terrio neighbors` outputs equal GDAL's VRT for mean,
  gaussian, u, max and median, with and without nodata, and the previous build's for 20 kernels and
  methods (40 outputs). Mean 3x3 on a 5610 x 7533 DEM, one thread: 1.31 -> 0.15 s.
- Remote files read over HTTP(S) share one connection pool per process (up to 64 idle connections;
  the /vsi file operations keep one pool per operation, as before), so files opened one after
  another or from many threads reuse warm connections rather than each opening its own. The pool
  is rebuilt when the timeout, connect timeout, user agent or proxy variables change, and in a
  forked child, which never uses or closes the parent's connections. Opening a STAC item set of 10
  Sentinel-2 dates x 4 bands over https on 32 threads took 18.6 s instead of 27.2 s (one run).
- GeoTIFF: Deflate tiles and strips are decoded by terrio with `fdeflate` (pure Rust) when the file
  and the host are little-endian and the samples are 8-, 16-, 32- or 64-bit integers (with or
  without the horizontal predictor) or Float32 or Float64 without a predictor. YCbCr and WhiteIsZero
  images, Float16 and complex samples, and RGB or CMYK images whose extra samples the `tiff` crate
  misreads keep their previous decoders. A stream ending before the chunk's samples, or with a wrong
  Adler-32 right after them, is an error; one cut in its trailer after the samples is read, as
  libtiff with zlib reads it. All 121 tiles of a Sentinel-2 L2A band decode as the `tiff` crate
  decodes them.
- Dependencies with RustSec vulnerabilities leave the build. ctutils, zstd and zstd-safe move to
  releases that fix them (0.4.8, 0.13.4, 7.4.0). wbvector is built without its KMZ and OSM PBF
  readers, which terrio did not use for its drivers, so zip 0.6 and protobuf 2 (through
  osmpbfreader 0.16) are no longer compiled; terrio reads OSM PBF with osmpbfreader 0.19 as
  before. With `TERRIO_WBVECTOR_FALLBACK=YES`, a zip archive named for no driver (`.xml`
  included) is still read as KMZ, now opened with terrio's zip 9: from the member the KMZ driver
  reads (its first `doc.kml` in any case, else its first `.kml` member), decoded as the KMZ
  driver decodes it, with wbvector's KML reader. An archive with two `doc.kml` members reads the
  last one, where it read the first. Three kinds of archive that failed are read: one named
  `.xml` with its members stored, one with its document in Latin-1, and one with an encrypted or
  bzip2-compressed member before its document.
- GRIB, netCDF, HDF5, WebP and SRTM tiles have no wbraster format any more, so wbraster's Zarr
  reader never reads them. In a build with the `gdal` feature and without `grib`, a `.grib2` path
  that is a Zarr store was decoded by wbraster's Zarr reader (ruzstd 0.8, RUSTSEC-2026-0344) with
  no option set; the GDAL backend reads it now, as it reads GRIB files in such a build.
- Raster operations use each selected band's nodata, and overview mask discovery reports I/O
  failures instead of silently losing validity (#627). Mosaics reject inconsistent band counts
  and target extents intersecting no source, including separate-band mosaics. Reclassification
  mapping-file inputs are restricted to regular files.
- Python's `write_raster` forwards dataset masks and streams eligible PMTiles/MBTiles writes.
  Tile archives that cannot represent a dataset mask are refused before creating output (#627).
- CI checks `Cargo.lock` against the RustSec advisory database (`cargo audit`, the `audit` job)
  on every pull request and push to main. `.cargo/audit.toml` ignores the five advisories of zip
  8.6.0 and ruzstd 0.8.3, which wbraster 0.2.1 requires, until a wbraster release depends on zip
  9 and ruzstd 0.9.1; since an ignore covers every version of a crate, a second step fails when
  the lockfile has any other vulnerability. Unmaintained and unsound crates are listed without
  failing the check.
- Warps with nearest or `average` resampling are faster, and so are bilinear warps past GDAL's
  4-tap threshold (output pixels over 1/0.95 source pixels across in either direction, 2 or more
  with `TERRIO_GDAL_COMPAT=3.13`); the arithmetic and its order are unchanged. Nearest from
  EPSG:32615 to EPSG:32616 of an 1100 x 1100 uint16 Sentinel-2 window takes 12 ms of kernel time
  instead of 29 (single-threaded).
- A zero-length numeric, enum or compound attribute of a multidimensional dataset is `null`, as
  GDAL 3.13.3's `gdalmdiminfo` prints it, where it was an empty list `[]`, in Rust, Python,
  JavaScript and CLI results and in Zarr copies. A zero-length string attribute stays `[]`. A
  netCDF snapshot leaves out these attributes and any empty list with no recorded native type,
  as `gdalmdimtranslate -of netCDF` does, where it wrote an empty int64 attribute that read back
  as `null`; a typed empty list is still written with its type.
- `terrio.xarray` (`engine="terrio"`, `open_rasterio`) skips applying a band's scale and offset
  when they are 1 and 0, and applies them in place otherwise: reads with `mask_and_scale` take
  19% less time (8000 x 8000 float32).
- `Raster.from_array` copies arrays 2.6 times faster, 6.9 times for views that are not C-ordered
  (169 MB float32): C-ordered arrays as one slice, others made contiguous by numpy, and the
  raster no longer filled with nodata before the data replaces it. `terrio::raster_from_data`
  builds a `Raster` from its data that way, as JavaScript's `rasterFromArray` now does.
- `terrio.rio.features.rasterize` looks burn values up in one array operation, not per pixel in
  Python: 9 times faster for 2,000 shapes on an 8000 x 8000 grid (`crop`/`mask` in
  `terrio.xarray`). Into an integer dtype, integer burn values stay exact (IDs above 2**53 and
  2**63 included) and are clamped to its range, where values outside it wrapped; other values
  are rounded half away from zero and clamped, NaN as 0, as rasterio 1.5.2 (GDAL 3.12.2) burns
  them, where fractions were truncated. Edge cases match rasterio but for integers above 2**52,
  which GDAL rounds through float64 and terrio keeps exact, and values of 2**64 and above into
  uint64, which burn its maximum where GDAL burns 0.
- `terrio translate` and `terrio convert` read a VRT of GeoTIFFs (or other files read by window,
  copied or picked by nearest neighbour) a strip of rows at a time when writing a GeoTIFF or COG,
  so a mosaic larger than memory can be copied or converted. Both read the whole
  VRT into memory as 64-bit values first: translating a 98304 x 114688 RGB mosaic to a COG asked
  for 270 GB and failed (#558). On a 16384 x 16384 RGB mosaic of 16 GeoTIFFs written as a JPEG
  COG, `translate` now peaks at 0.5 GB and `convert` at 0.8 GB, down from 10.3 GB, and the files
  are the same, byte for byte. Strips are made of the source tiles' rows. The input is read
  within 5% as much as before on a tiled GeoTIFF and a 4-tile VRT mosaic, and 40% more on the
  16-tile JPEG mosaic (168 to 235 MB), and a VRT source copied
  pixel for pixel is read without a margin around each window. `translate` streams any input read by window this way when the output
  copies a window of the input or is resized by nearest neighbour or a bilinear, cubic or cubic
  spline kernel from the overview `--overview AUTO` chooses; outputs resized by average, RMS,
  mode or Lanczos, or from a level read alone, are still made whole first.
  A strip holds about 64 MB of values, or one row of the source's tiles when that is larger and
  at most 2 GB (1.2 GB for the reporter's mosaic), and a few strips are in flight.
  `translate_lazy_to_file` is the Rust entry point.

- Warps with `sum` resampling give each output pixel the sum of the valid source pixels it
  overlaps, each weighted by the share of its area inside the output pixel (on the source grid, a
  quadrilateral when the output grid is turned or reprojected), so that an output grid covering a
  source keeps its total, up to floating-point rounding in a floating-point output (a Float32 one
  rounds each pixel to 32 bits), and up to the rounding of each pixel to a whole number and its
  clamping to the type's range in an integer one (a Byte output stores 255 for a sum of 400). An
  upsampled output pixel took the whole value of its source pixel, an output pixel overhanging the
  source's edge counted as covered whole, and one much larger than the source was left empty; a
  reprojected `sum` also changed with the memory limit it was warped under. VRT sources resampled
  with `sum` share their pixels by area too, also from a source window with fractional edges, which
  was copied pixel for pixel when it spanned as many pixels as its destination, and their sums reach
  the band's type unrounded: they were rounded to the source's type, which dropped a Byte source's
  fractions and capped its sums at 255.
- Changed default: `sum` now uses overview estimates under `AUTO`/`AUTO-n`, instead of reading
  full resolution. This is a numerical compatibility change. Totals and nodata footprints can
  change: partly nodata overview blocks count
  their valid-pixel mean for the entire block and can assign values to otherwise nodata output
  pixels. Use `--overview NONE` for exact full-resolution validity and sums.
  A `sum` that reads an overview counts each of its pixels for the source pixels it stands for,
  `(W / w) × (H / h)` for a `w × h` overview of a `W × H` source (exact ratios, also where the
  factor does not divide the size), so that it estimates the source's total at the overview's
  cost, whether the automatic choice gives the overview (`--overview AUTO`, the default, and
  `AUTO-n`; see `terrio::ops::warp::SUM_AUTO_OVERVIEW`) or a level is given (`--overview n`,
  `overview=n` in Python, a `terrio.rio` dataset opened with `overview_level=n`, the source of a
  warped VRT opened at `OVERVIEW_LEVEL`). It added the overview's pixels, each the mean of a block,
  which gives the total divided by the factor squared: 0.39% of it from an overview at 16, 0.024%
  at 64. `--overview NONE` (`overview="NONE"`) sums the full resolution exactly, reading all of it.
  A reduced read of the whole of a `sum` `WarpedVRT` (`read(out_shape=...)`, of any of its bands)
  is warped into the buffer's grid from the source's overview that the read's implicit overview is
  warped from, counted the same way: a read of some of the bands, or of a VRT georeferenced by
  GCPs, resampled the VRT's pixels. The estimate is the total, up to rounding, for an `average`
  overview of floating-point data without nodata when the footprint covers complete overview
  cells; crops through those cells can have substantial total error. Over 256 × 256 outputs of a
  16384 × 16384 raster at 16, 32 and 64 times its pixel size, it was within 2 × 10⁻⁷ of the
  total of Float32 and Float64 data (windows whose edges cut overview pixels), 0.4% to 0.6%
  above it for UInt16 data, whose averages are rounded to whole numbers at each level, and 1.4%
  to 2.6% above it for Float32 data 7% nodata, in two corners and in holes 40 pixels wide: an
  overview pixel of a block partly nodata counts its mean for the whole block (a block wholly
  nodata stays nodata). An overview resampled otherwise than by average gives an estimate from a
  sample of the pixels. A sum outgrows small integer types: give a coarse `sum` a floating-point
  output type (`--ot`, `ot=`, a `WarpedVRT`'s `dtype`), as a UInt16 output stores 65535 for any
  larger sum.
- Rust `WarpOptions` adds `sum_scale` (default `1.0`) for sources opened at an overview
  level. Exhaustive struct literals must add `sum_scale: 1.0`; literals using
  `..Default::default()` need no change.
- A `sum` is refused before its source is read when it would hold more than 4 GiB, estimated as the
  source window an output chunk reads and 8 bytes per pixel of it for the pixels' shares (12 bytes
  per pixel for one Float32 band), with the copies a conversion to another working type holds at
  once (a `WarpedVRT`'s `dtype`, a warped VRT's working type): a coarse output reads the whole
  source in one chunk, and a `sum` with several sources or a cutline holds every source whole. The
  error, `Error::ResourceLimit` (Python `ResourceLimitError`), names how to sum an overview level
  instead (`--overview n`, `overview=n` for `terrio.warp`, or a source opened with
  `overview_level=n` in `terrio.rio`) and `TERRIO_WARP_SUM_MAX_BYTES`, a positive byte count, which
  changes the budget; a `sum` read of a `WarpedVRT` and a `sum` `terrio.rio.warp.reproject` of a
  band or dataset are refused the same way. A 1 × 1 `sum` of a 16384 × 16384 Float32 band (3 GiB)
  passes, and one of a 32768 × 32768 band without overviews, or with `--overview NONE` (12 GiB),
  now errors, where it held the whole window in memory; a `sum` of several sources over 4 GiB in
  all now errors at any output size, where it held them all.
- A `sum` read of a `terrio.rio` `WarpedVRT` warps a region whose source window's working memory
  exceeds its `warp_mem_limit` (64 MB by default) a part at a time, halved along its longer side
  until each part's window fits, down to single pixels, and each part from its own window: the
  pixels are the same, bit for bit. A reduced read of the whole VRT over a large source without
  overviews held the source window of half its output at once, whatever `warp_mem_limit`; it now
  holds one part's: a 256 × 256 Float64 read of a 16384 × 16384 UInt16 band without overviews
  peaked at 2,231 MiB of resident memory, and now at 226 MiB. `TERRIO_WARP_SUM_MAX_BYTES` bounds
  each part's window, refused before any is read: a part fits `warp_mem_limit` unless it cannot be
  split (one output pixel) or is kept whole, so the budget no longer refuses a read for its footprint alone.
  Several bands with source and output nodata values are warped whole, as whether a sum stored on
  the output nodata value is moved off it depends on whether the window holds a nodata pixel.
  A region one of whose halves cannot be transformed is also kept whole.
- A `sum` read of a `terrio.rio` `WarpedVRT` whose `dtype` holds every value of the source's type
  (uint16 or float32 in float64) takes each source window in its own type instead of converting
  it to the VRT's: the kernel reads each value as a float64 either way, so the pixels are the same,
  bit for bit, and a uint16 window of a float64 VRT is held in 2 + 2 bytes per pixel (the window
  and the copy the warp takes) instead of 8 + 8 once converted: the 256 × 256 read above now peaks
  at 226 MiB. `TERRIO_WARP_SUM_MAX_BYTES` counts such a window in the source's type only. A
  `dtype` that does not hold the values (float64 in float32, floats in an integer type) still
  converts the window first, and the budget counts both types.
- With `GDAL_INGESTED_BYTES_AT_OPEN` (or `TERRIO_INGESTED_BYTES_AT_OPEN`) above a block (64 KiB
  by default), opening a remote file that the process-wide cache holds takes the ingested blocks
  from there and requests only those it no longer holds. Every reader of a file requested them
  again (twice for each `terrio.rio.open`), so that opening a URL again was never served from the
  cache.
- netCDF: a `Byte`, `Short` or `Int` variable flagged `_Unsigned` reads its `valid_range` (or
  `valid_min` and `valid_max`) as unsigned too, as GDAL does. Such a range holding negative bounds,
  as GOES ABI L2 products' `[9200, -9536]` does, made every pixel nodata.
- netCDF: `Int64` variables flagged `_Unsigned` are read as `Int64`, as GDAL reads them, where they
  were read as `UInt64` without nodata, and with every pixel `0` given a `valid_range`; without
  `_FillValue`, they take netCDF's default `Int64` nodata (`-9223372036854775806`). An
  inverted `valid_range` (or `valid_min` above `valid_max`) is ignored, as GDAL ignores it, where
  it made every pixel nodata (#553).
- Python and JavaScript: `ZonalReducer` computes zonal statistics from arrays you produce strip
  by strip (after your own per-pixel transforms, say), with the results of `zonal_stats` for a
  raster holding the same values: `windows()` lists the strips to supply, `stream()` reduces one
  band and `finish()` returns one array per statistic. The CLI and MCP take rasters, which
  `zonal-stats` already reduces this way.
- Zonal statistics at datacube scale: zones are computed once per distinct raster grid and
  shared by every raster on it; rasters are read lazily (local, remote, STAC, Zarr) in strips of
  block rows, only where zones lie, and in parallel, and the memory a reduced raster freed is
  returned to the system (Linux, glibc). `zonal-stats` on 100 Sentinel-2 COGs and 10,000 fields
  (`mean`, 32 threads) takes 4.0 s and 0.8 GB of peak memory, where 0.7.0 took 80 s and 12.7 GB,
  with the same results (relative differences under 2e-14). Median, quantiles, mode, minority
  and variety reduce a multi-band raster's bands in groups whose values fit 1 GiB: `median` over
  a zone covering a whole 10-band Sentinel-2 tile takes 24 s and 2.8 GB, where 0.7.0 took 46 s
  and 5.2 GB; on 10,000 fields, 2.6 s and 1.0 GB, where it took 18 s and 2.5 GB.
  `ops::zonal::zonal_stats` takes
  `ZonalSource`s (a `LazyRaster`, or a path opened only while it is read so that thousands of
  files stay within the open-file limit, and its bands); `zonal_stats_with` hands each finished
  band to a sink instead of building a layer. `ops::zonal::{ZonalReducer, ZonalStream}`
  reduce arrays supplied strip by strip on an `ops::rasterize::Grid`.
- **Breaking (Rust API, `terrio::ops::zonal`):** the CLI, Python and JavaScript are unchanged.
  - `zonal_stats(zones, &mut sources, &options)` takes `ZonalSource`s instead of a slice of
    `ZonalInput`s (removed). Wrap a raster in memory with `LazyRaster::from(dataset)`, open one
    with `open_raster_lazy` (then `.into()` a `ZonalRaster`), or give its path
    (`ZonalRaster::Path`), and name each band with `ZonalBand::new(band, prefix)`:

    ```rust
    // 0.7.0
    zonal_stats(&zones, &[ZonalInput { prefix: "dem".into(), raster: &dem, band: 1 }], &options)?;
    // now
    let mut sources = [ZonalSource { raster: LazyRaster::from(dem).into(), bands: vec![ZonalBand::new(1, "dem")] }];
    zonal_stats(&zones, &mut sources, &options)?;
    ```

  - `ZonalWeight::raster` is an `Arc<Mutex<LazyRaster>>`: build it with
    `ZonalWeight::new(raster, band)`.
  - `Statistic` has new variants, so exhaustive `match`es need the new arms; it no longer
    implements `Eq` (`Quantile` holds an `f64`), and `Statistic::name` returns a `String`.
- New zonal statistics `variance`, `cv`, `quantile_P`, `mode` (`majority`), `minority` and
  `variety`, checked against GDAL masks + NumPy and exactextract 0.3.0.
- Labelled zonal inputs: `zonal-stats --inputs FILE.csv` (`path,time,label,band`) and
  `--raster @FILE`; dicts or a DataFrame in Python, `{raster, time, label, band}` objects in
  JavaScript. Labelled fields are named `TIME_LABEL_STATISTIC` (`TIME_LABEL_bN_STATISTIC` for
  a label over several bands). Outputs that would exceed GeoPackage's 2000 columns fail before
  rasters are read.
- Zonal statistics reduce each run of pixels in a loop of its sample type, and track the running
  mean and M2 only when stddev, variance or cv is requested: about four times less CPU than
  before. `mean` is the sum over the count, as exactextract computes it (within 3e-12 of 0.7.0's
  running mean on 10^7 float32 pixels), whatever other statistics are requested.
- Fractional zonal coverage clips each ring to rows and boundary cells (axis-aligned
  Sutherland–Hodgman and shoelace areas) instead of general polygon overlays: about ten times
  less coverage time, with the same exact cell areas within floating-point roundoff.

- terrio Web runs the terrio command line in the browser at https://terrio.dev/web/: the CLI
  compiled to `wasm32-wasip1` runs in a Web Worker on an in-memory workspace, with forms built
  from `terrio --json-usage` as in `terrio ui`, and reads `https://` URLs (and public `s3://`
  and `gs://` objects) by range (#576).
- Typing in the `terrio ui` file browser, or the terrio Web workspace picker, jumps to the next
  entry whose name starts with the typed text; the arrow keys, Home and End move between
  entries (#600).
- `terrio-crs` 0.2.3 adds `list_crs`, the registry CRS listing above, and hardens grid parsing.

## 0.7.0 (2026-11-03)

- Visualization: `terrio::ops::render` draws a raster or vector dataset as 8-bit RGBA, reading a
  raster from the coarsest overview that covers the output, with stretches, eight colormaps,
  palettes and transparency for nodata, masks and alpha. `terrio preview` writes a PNG or draws in
  the terminal (Kitty, iTerm2, sixels or half blocks), the MCP `preview` tool returns the image,
  and `terrio view` serves a local pan-and-zoom map. Python and JavaScript expose the same
  rendering (#513).
- `viewshed --om ACCUM --os N` sums visibility from a regular grid of observers and normalizes it
  to Byte as GDAL 3.13 does, through Rust, CLI/MCP, Python and JavaScript/WASM (#288).
- SQL: attribute `GROUP BY` with per-group aggregates, ordering and limits, and the spatial
  functions `ST_Area`, `ST_Length`, `ST_Intersects`, `ST_Buffer`, `ST_Transform` and
  `ST_Centroid` (#288).
- KML and KMZ keep shared style ids in a style table (`style_table` in Rust and Python,
  `styleTable` in JavaScript), as GDAL's LIBKML driver does, and write it back; `fill` and
  `outline` flags and inline styles merged over shared ones follow KML (#393).
- CAD drawings read polyface meshes and MESH entities as 3D multipolygons, and leave out
  entities they do not support with a warning instead of failing the drawing (#501).
- A dataset with a single named layer accepts its file stem as the layer name too, through native
  readers, in-memory codecs and the GDAL backend, with one diagnostic for a missing layer (#529).
- The WebAssembly package can be built with a selection of scientific formats, such as NetCDF and
  HDF5, as a single module (#503).
- `terrio-crs` 0.2.2 adds the two-point form of oblique Mercator, and
  `SpatialRef::parse_literal`, which parses a CRS definition without reading it as a file path.
- `Workbook::open_bytes` now enforces the same compressed-size limit as `Workbook::open`.
  Workbook authoring and editing are checked against openpyxl in CI, including retained
  chart, drawing, table and theme parts (#405).
- Opening a vector dataset with layer names refuses a name no layer has, rather than reading
  the layers the other names match, as GDAL refuses a layer it cannot fetch (#521).
- A local `.aux.xml` sidecar's band `ColorInterp` overrides a GeoTIFF's and applies to other
  rasters read whole, as GDAL reads it, so `preview`, `render` and `_repr_png_` draw an alpha
  band it names. The renderer now reads a lazily opened GeoTIFF's color interpretations too:
  its own alpha band is drawn, and without `bands` the bands it names Red, Green and Blue are
  drawn as RGB, in that order and whatever their type, where it drew the first three bands of a
  Byte file, or band 1 otherwise (#521).
- Rendering scales alpha as GDAL's warper does: 2^NBITS - 1, 65535 for UInt16, 32767 for
  Int16 (was 255) and 255 otherwise, floating point included (#521).
- Rendering a level without a fitting overview reads its sampled rows a row of blocks at a
  time, decoding each block once (a 4000 x 4000 tiled GeoTIFF drew in a twelfth of the time),
  and map views of vector layers index the features once instead of scanning and cloning them
  for every tile (#521).
- `LazyRaster::read_resampled` reads a window of some bands into an output of another size as
  GDAL's `RasterIO` reads it (`gdal_translate -outsize`, rasterio's `out_shape` reads): from the
  overview GDAL chooses, or the level `gdal_translate -ovr` names, by nearest neighbour or with
  the kernels of `RasterIOResampled`, pixels weighted by the level's mask band, nodata values or
  alpha band. `read_resampled_masks` reads their mask bands the same way (#429).
- `terrio translate --outsize/--tr` reads a raster read by window from its overviews, as
  `gdal_translate` does, rather than reading it whole at full resolution: a 512 x 512 output of a
  16384 x 16384 COG reads its 512 x 512 overview. `--overview` (`--ovr`) chooses the level as
  `gdal_translate -ovr` does (#429).
- Mode overviews and resampled reads of a raster whose nodata value is NaN fill a footprint
  without a valid pixel with 0, as GDAL does (`GDALIsValueInRange`), rather than NaN.
- Zonal statistics use each selected band's own nodata value in every membership mode,
  fixing multi-band inputs whose nodata differs from band 1. Fractional coverage and
  aligned weighting rasters are available across Rust, CLI/MCP, Python and Node/WASM (#288).
  `ZonalOptions` remains a concrete type without a lifetime parameter; new weights use
  shared `Arc<RasterDataset>` ownership. Rust callers with exhaustive struct literals
  or `Statistic` matches must account for the new fields and weighted variants;
  struct updates using `..Default::default()` retain the defaults.
- `terrio::xlsx::Workbook::open` and `open_bytes` read a workbook to edit and save. Parts the model
  does not hold, such as charts and macros, a sheet's other elements, and unedited cells and settings
  are written back as they were. The workbook is held in memory whole, its parts expanding to at most 8 GiB,
  and cells are charged by the memory they take, which keeps opening and saving near 8 GiB at most
  (measured: 2 million cells peak at 0.9 to 1 GB).
  `Workbook::layer` and `add_layer` view sheets as layers (#405).
- Read-only OGC API Features discovery and bounded paging through Rust, CLI/MCP,
  Python and JavaScript/WASM. Explicit `OAPIF:` URLs support collection selection,
  spatial/temporal queries, advertised CRS and axis rules, and scalar JSON schemas.
  Nested properties are preserved as JSON text; unsupported schema references fail
  explicitly. Incomplete pagination fails when `numberMatched` or a next link
  reveals missing features; otherwise a final page ends the read (#288).
- Native JSON requests send a caller- or document-supplied `Accept` header in place of
  the default `application/geo+json, application/json` instead of sending both, so STAC
  link `headers` that set `Accept` now control content negotiation (#288).
- `terrio::xlsx::Workbook` writes workbooks laid out for people: sheets, typed cells at their
  positions, merged ranges, column and row settings, cell formats, frozen panes, filters, list
  validations, defined names, hyperlinks, comments, print setup and document properties (#405).
- XLSX layout options beyond GDAL: `HEADER_ROWS`, `RANGE` and `FIRST_ROW` when reading, and
  `HEADER_STYLE`, `FREEZE_HEADER`, `AUTOFILTER`, `COLUMN_WIDTH`, `DATE_FORMAT`, `DATETIME_FORMAT`
  and `CREATION_TIME` when writing. A workbook's sheets may expand to 8 GiB together (#405).
- The `XLSX` driver reads and writes `.xlsx` and `.xlsm` workbooks in pure Rust, natively and in
  WebAssembly, as GDAL's driver does: a layer per worksheet, with the `HEADERS` and `FIELD_TYPES`
  open options. Naming coordinate or WKT columns reads geometries from them, and the `GEOMETRY`
  layer creation option writes them (#405).

- Remote GeoJSON and GML responses open by detected content when their URLs have no
  file extension, including WFS GetFeature requests (#494).
- XML element-count and nesting budget refusals report `ResourceLimitError` in Python,
  including palette XML reads, consistently with other parser resource limits.
- Native HTTP builds read WFS 1.0/1.1/2.0 services by `WFS:` endpoint or
  GetCapabilities URL, list layers without downloading features, and read selected
  simple-feature layers with schemas, CRS and configurable paging (#495).
- GML source IDs resolve namespace aliases. Unrelated prefixed `id`/`fid`
  attributes are no longer treated as source IDs.
- The `ESRIPBF` driver reads the protocol buffer of ArcGIS feature-service queries (`f=pbf`), which
  GDAL has no driver for: files recognized by content, and query URLs read page by page as
  `ESRIJSON` reads them, with the `ESRIPBF:` prefix (#475).

- Resource and allocation refusals are terminal across native and optional GDAL reads. Python
  reports them as `ResourceLimitError` (a `MemoryError`), replacing `InvalidArgumentError`
  for GRIB/ESRIJSON limits, `TerrioError` for decoded-byte limits, and `TerrioIOError` for
  I/O allocation failures. The audited native parser, expansion, chunk,
  archive, listing and metadata budgets also replace prior `InvalidDataError`/`UnsupportedError`
  refusals with the resource class. Update exception handlers accordingly.
  GDAL vector reads, including fallback
  reads, now have a default 1 GiB retained-data estimate; previously successful large reads can
  require raising `TERRIO_GDAL_MAX_VECTOR_BYTES` to a positive byte count (#485).

### Projections

- `+proj=omerc` with two points (`+lat_1`/`+lon_1`, `+lat_2`/`+lon_2`) and no
  azimuth is now computed as PROJ does; it was refused. GDAL's WKT1
  `Hotine_Oblique_Mercator_Two_Point_Natural_Origin` (with GDAL's or ESRI's
  parameter names) and WKT2 `Hotine Oblique Mercator Two Point Natural Origin`
  are read, and the former is written.

## 0.6.1 (2026-11-01)

- CityJSON 1.1 and 2.0 and CityGML 2.0 and 3.0 are read and written as flat XYZ features through
  Rust, the CLI and MCP, Python and JavaScript. They do not keep lossless city-model topology,
  textures or materials (#464, #470, #473, #480).
- `terrio [command ...] --json-usage` prints a versioned, still unstable JSON catalog of the
  commands (#461).
- CADRG `A.TOC` indexes can be created from existing frame files through every API (#446).
- Python and JavaScript expose contour, footprint, buffer, grouped dissolve, geometry validity and
  repair, zonal statistics and multipart splitting directly (#445, #447).
- `stream::GpkgLayersWriter` writes interleaved multi-layer GeoPackages from Rust (#458).
- Python `to_bytes` and JavaScript `toBytes` reject several layers for a single-layer format
  rather than writing only the first (#445).
- xarray `to_raster()` exports reprojected masked integer rasters as floating point with NaN
  nodata when their integer encoding cannot hold the new borders (#463).
- `terrio-crs` 0.2.1 adds `Transformer::with_reverse_degree_division`, which `terrio` needs, and
  accepts antimeridian rounding in the Mollweide and Wagner IV and V inverses (#458, #472).
- Rust: `VectorOpenOptions` has a new `feature_server_paging` field and `VectorWriteOptions` new
  `cityjson_version`, `citygml_version` and `citygml_lod0_surface` fields, so a struct literal of
  either type without `..Default::default()` no longer compiles.
- The `ESRIJSON` driver reads the JSON of ArcGIS feature-service queries as GDAL's does: files
  recognized by content, and query URLs read page by page, with the `FEATURE_SERVER_PAGING` open
  option and the `ESRIJSON:` prefix.
- `terrio ui` serves a local page with a form for every command, a file browser, the equivalent
  command line and cancellation. It listens on 127.0.0.1 only and needs a per-session token. The
  `--json-usage` catalog records whether each option is `hidden`.
- Warps map output pixels to the source with GDAL's degree rounding on every platform, except
  between Web Mercator and WGS 84, so warped pixels can change in the last bits.
- On glibc Linux, projections call the installed C library's `asinh` and `atanh`, so coordinates can
  change in the last bits and are no longer reproducible across glibc releases. With the warp
  change, the #253 bilinear warp and county cases match GDAL 3.13.3 exactly.
- `terrio info` of a rotated raster reports the extent of its four corners, and prints the
  geotransform in place of a pixel size. South-up rasters lazily read report ordered bounds (#468).
- `terrio formats` lists EPT as written, and the compression help and errors list LERC and JPEG XL
  (#467).
- The command line page opens with every command in alphabetical order, with its `--help`
  summary, and a test keeps the list current. The rest of the site was corrected against the code.
- The documentation site runs the notebooks in the browser with JupyterLite, with
  terrio's wheel served by the site and installed by each notebook, at
  <https://terrio.dev/notebooks/>.
- `terrio.rio.MemoryFile` given PNG, JPEG or WebP bytes without a filename or
  `ext` names its file for their format, so they open (#451). Other bytes are
  named `.tif`, as before.
- `open_raster` (eager or lazy) and `validate_cog` name a missing local file, or
  a directory, in their errors, as in `'dem.tif': No such file or directory (os
  error 2)` (#451). The error's kind and its Python class are unchanged.
- A first range request answered 206 with an unknown total length
  (`Content-Range: bytes 0-16383/*`) fails with its own message, distinct from
  that of a 206 without `Content-Range` (#451).
- `terrio --help` and the nested command lists are sorted alphabetically, with a
  one-line summary of at most 60 characters per command. Details such as the
  matching GDAL or PDAL tool moved to each command's own `--help`.
- Homebrew installs the `terrio` command on macOS and Linux, with `brew install
  --cask opengeos/terrio/terrio`. Each release tests the cask and updates the tap.

## 0.6.0 (2026-10-31)

### Standalone CRS crate

- `terrio-crs` 0.2.0 carries the CRS work since 0.1.0: geocentric and IAU CRSs,
  PROJJSON, and more projections. `TransformOptions` has a new public field,
  `promote_to_3d`: struct literals need it or `..Default::default()`.
- The crate's default build has no C dependency, on native targets as well as
  WebAssembly. Its default features changed: Zstandard TIFF grids are no longer
  read unless the optional `libzstd` feature (the zstd C library) is enabled, and
  such a grid is treated as unavailable, so a transformation that needs it falls
  back to the next operation, possibly a ballpark one, without an error. Set
  `only_best` (`ONLY_BEST=YES`) to get an error instead. PROJ's grids are
  DEFLATE-compressed.

### No C dependencies

- The default builds of the CLI, the Python package, the Rust crates and the JavaScript
  package have no C dependencies, and CI builds them without a C compiler.
- `libzstd` is no longer a default feature of `terrio`. Zstandard GeoTIFF and EPT tiles are decoded
  and written with `ruzstd`, which decodes more slowly and writes at its fastest level (about zstd's
  level 1) whatever level is asked for. Enable `libzstd` to use the zstd C library.
- Zstandard GeoParquet is read with the same codec, rather than through the `parquet` crate's zstd.
- HTTPS uses `rustls-graviola` rather than `ring` on x86-64 and AArch64. An HTTPS request panics on
  a CPU without the features it needs; see [Architecture](docs/architecture.md#pure-rust).

### Raster dataset masks

- Preserve internal GeoTIFF and `.msk` validity masks in `convert`, including
  extracted windows and overviews. Stream masks alongside GeoTIFF/COG pixels
  and use them when generating COG overviews. Lazy warps, CLI output and Python
  inputs now apply source masks, including multiple sources and cutlines (#431).
- Masked inputs are refused, rather than written without their mask, by
  `convert` to any output other than GeoTIFF and COG (PMTiles, MBTiles and GDAL
  drivers included), by `convert --append` and by `convert --t-srs`. Write
  GeoTIFF or COG to keep the validity, or use `warp` to apply it. The library,
  Python and JavaScript writers refuse tile archives but keep the pixel, alpha
  and nodata serialization of other non-GeoTIFF formats, which do not store the
  mask.

### Docker image

- Publish the `terrio` command-line tool as a Docker image for linux/amd64 and
  linux/arm64 to the GitHub Container Registry (`ghcr.io/opengeos/terrio`) with
  each release.

### Licensing

- Geometry routines are ports of JTS or independent implementations (#402).
- Point cloud radius searches sort with Rust's standard library (#414).
- The repository follows the [REUSE specification](https://reuse.software): files
  adapted from other projects carry SPDX headers naming their sources, and
  `NOTICE` lists every upstream project and its copyright holders (#415, #435).
- `LICENSE` names its copyright holders again (#416).
- Package metadata declares MIT AND MPL-2.0: the point cloud eigensolver
  (`pointcloud/filters/selfadjoint.rs`) is MPL-2.0 (#435).
- Earlier releases ship older notices; upgrading is recommended.

### Geometry implementation provenance

- Replace the GEOS-derived simplification, hull, tile-validity, spatial-packing
  and clipping-envelope kernels with attributed JTS 1.20.0 implementations under
  EDL-1.0. Replace the tile writer's linework repair independently, preserving its
  isolated implementation and behavioral evidence. The complete old repair
  module and helpers are removed. Public signatures are unchanged; simplification,
  hull and tile-validity outputs can differ from earlier releases, including
  ring starts, orientation and some geometries. The
  [compatibility record](docs/jts-provenance.md) describes the observed behavior
  and numeric limits. Polygon hulls can return an error when no non-degenerate
  finite frame can be constructed. Repeated mesh edges and unclosed boundary
  walks also return errors instead of overwriting adjacency or losing components.
  Polygon hulls require valid, non-overlapping input; mixed degenerate components
  can error, and invalid-input output is not guaranteed to match GEOS.
  The previous upfront ring-crossing rejection is not preserved: invalid inputs
  are not guaranteed to return the former "run make-valid first" error.
- Polygon hulls keep holes on their containing outer shell when an island
  touches a hole vertex, rather than assigning the hole to that smaller island.
- Tile conversion now fails explicitly on repair invariant violations instead
  of silently dropping a feature or emitting unrepaired geometry. One such
  failure stops the conversion, including a multi-zoom run.
  Tile encoding errors identify the layer, feature ID and index, and tile Z/X/Y.
- Polygon tile encoding reports an error when a signed cursor delta cannot fit
  in 32 bits. The [provenance inventory](docs/geos-retirement-audit.md) records
  reference comparisons, collinear-ring ordering differences and the existing
  approximate clipping-failure predictor.

### Terrain

- `terrio dem color-relief` and Python's `terrio.dem(path, ..., dst=path)` read the DEM and write
  the output a strip of rows at a time, as `terrio dem` already did for the other products
  (Rust: `color_relief_to_path`, and `ColorMap::parse_lazy` for color files with percentages).
  A path-to-path `terrio.dem` now returns the result opened lazily from `dst` instead of in
  memory; the pixels are unchanged. On a 15,000 x 12,000 Float32 DEM, a color relief with alpha
  peaks at about 560 MiB (160 MiB with `max_memory_mib=256`) instead of 7,569 MiB.
- `--max-memory` (CLI), `max_memory_mib` (Python) and `DemOptions::max_memory_mib` set the strip
  height from a memory budget, like `gdalwarp -wm` (by default, strips of about 64 MiB of input
  values, as before). The values do not depend on it.
- The in-memory `color_relief` colors the band directly into the Byte output, in parallel,
  instead of holding a Float64 copy of the band and four Float64 output planes.
- `dem_to_path` and `color_relief_to_path` read a DEM that is also the output whole first,
  instead of truncating it while it is read.
- On Unix, an output that is a hard link to an input now counts as that input wherever an output
  may replace its input: the DEM paths, `warp`, `mosaic`, `LazyRaster::write` and pansharpening
  read the input whole first (or refuse, for a VRT output), as for the same path. On Windows, a
  hard link is not detected.
- `terrio dem` names `--max-memory`, not `max_memory_mib`, when it refuses a budget for an output
  that is a hard link to the input.

### Formats

- GeoJSON and GeoJSONSeq outputs write a field as each feature's `id` member with GDAL's
  `ID_FIELD` and `ID_TYPE` creation options (`--lco`, `GeoJsonOptions::id_field` and
  `id_type`), so the string identifiers read from a GeoJSON `id` go back out as RFC 7946 `id`
  members. `GeoJsonOptions` is no longer `Copy`.
- KMZ archives can carry files such as the icon images of `SYMBOL` styles (#394):
  `VectorWriteOptions::kmz` (`KmzOptions::resources`), `terrio convert --kmz-resource`, Python's
  `kmz_resources=` and JavaScript's `kmzResources` pack them beside the layer documents, where
  relative icon links resolve.
- HEC-RAS geometry (`.g##.hdf`) and plan (`.p##.hdf`) HDF files are read as
  vector layers (the `HECRAS` driver, the `hecras` feature, on by default), through the
  [`ras-commander-fast-hdf`](https://crates.io/crates/ras-commander-fast-hdf)
  engine: 2D mesh cells, cell centres, faces, face points and perimeters (with
  the stored 2D flow area table); cross sections (with station-elevation,
  Manning's n and ineffective areas as JSON fields), river lines, storage
  areas, structures, boundary-condition lines, breaklines, refinement regions,
  reference lines and points, junctions, pump stations, and pipe conduits and
  nodes, each with its stored attribute columns. Stored results join through
  open options (summary maxima and minima with their times, time-step values,
  series extremes, cross-section, structure, boundary and reference results).
  The CRS is the stored `Projection` WKT. A file is claimed only when its root
  `File Type` is `HEC-RAS Geometry` or `HEC-RAS Results`; other HDF5 and
  NetCDF files are not affected. Compared with h5py on the HEC-RAS 7.0.1 files
  of a public corpus: every value identical. See `docs/hecras.md`.
- `hdf5-reader` and `netcdf-reader` are the crates.io 0.10.1 releases; the
  `[patch]` to a netcdf-rust branch is gone (its fix, roteiro-gis/netcdf-rust#95,
  is in 0.10). The HEC-RAS engine uses the same `hdf5-reader`, so a build
  compiles one HDF5 reader.

- SRTM HGT tiles are read and written (the `SRTMHGT` driver), as GDAL's SRTMHGT
  driver does: 3", 1" and 0.5" tiles georeferenced from their name
  (`N37W120.hgt`), `.hgt.zip` archives, and the NASADEM and water body variants.
  Tiles are written as Int16 with -32768 for nodata; a grid of another size is
  refused.
- SRTM HGT tiles and the other raw-layout rasters (EHdr, ENVI, SAGA, ERS,
  Idrisi, Surfer 6 binary grids) are read in place (#333): `open_raster_lazy`
  reads only the header, a window reads only the rows it covers, and `info`
  decodes no pixels. Remote SRTM tiles are read with HTTP range requests, and
  `convert` to a GeoTIFF or COG writes these inputs a strip at a time.
- Lazy GeoTIFF reads keep the tile or strip offsets and byte counts of each
  image (full resolution or overview) after its first window read (#348): later
  windows of the image no longer read and decode both tables again, nor does
  terrio's own codec (LZW and the other compressions it decodes) read them a
  second time, and mask reads no longer copy the mask's tables. Windows decoded
  on the calling thread (one chunk, or remote and sparse files) no longer cost
  more as the image has more tiles; the threads decoding the chunks of larger
  windows of local files still each read the tables, as does moving to another
  overview. The tables kept take 16 bytes per chunk of each image read.

### GeoPackage

- `terrio gpkg-repack` (CLI, and the `gpkg-repack` MCP tool) compacts a native GeoPackage in
  place, rebuilding every B-tree from its encoded records and preserving rowids, SQL objects,
  text encodings, rasters and auto-vacuum pointer maps. Python `gpkg_repack(path)` and
  `gpkg_repack_bytes(data)`, and JavaScript `gpkgRepack` and `gpkgRepackBytes`, expose the same
  operation. Scope and storage safety are in [docs/cli.md](docs/cli.md#geopackage-repacking).

### Remote I/O

- Signed S3 uploads of local files over 8 MiB sent over HTTPS read the file once
  per attempt instead of twice (#335), as a retried, redirected or
  region-rerouted request reads it again: they are signed with
  `UNSIGNED-PAYLOAD`, as the AWS SDKs sign S3 uploads over HTTPS, and the body
  is streamed. The signature no longer covers the body of these uploads; TLS
  protects it in transit. Over plain HTTP, and for smaller or staged uploads,
  the payload hash is signed as before.

### Breaking changes

- Dataset/VSI paths retain leading and trailing whitespace across CLI, Python, JavaScript
  and MCP (#372). Native filenames and virtual keys with edge whitespace are distinct from their
  trimmed neighbors; callers must normalize pasted paths/URLs themselves. `@FILE` lines
  still apply their file-list whitespace rules.
- Native Unix SQLite in-place append/update and recovery propagate parent-directory open/fsync
  failures. Filesystems without directory fsync support can fail before page writes. An error
  after journal deletion reports committed changes or completed recovery with unconfirmed
  durability; do not blindly retry an append. Native append also refuses linked/special
  journal, WAL and shared-memory sidecars before recovery, and refuses a database file with
  hard-link aliases (Unix `nlink > 1`).
- VRT `SourceFilename` values retain trailing whitespace and newlines, matching GDAL.
  Remove formatting whitespace from inside the element when it is not part of the filename;
  encoded leading whitespace and CDATA remain significant.
- Signed S3 uploads of local files over 8 MiB over HTTPS use `UNSIGNED-PAYLOAD`
  (#335). An S3-compatible service, or a bucket policy, that refuses it now
  rejects those uploads; they can be sent over plain HTTP to keep a signed
  payload, with `AWS_HTTPS=NO`, or an `http://` `AWS_S3_ENDPOINT` when the
  endpoint names its scheme (an `https://` endpoint ignores `AWS_HTTPS`). Plain
  HTTP does not encrypt the request body or headers, including
  `x-amz-security-token` for temporary credentials; use this workaround only
  over a trusted connection.
- A path-to-path Python `terrio.dem(src_path, ..., dst=path)` (other than to a VRT) returns the
  result opened lazily from `dst` instead of in memory: the returned `Raster` reads `dst`, which
  must stay in place and unchanged while the `Raster` is in use.
- `DemOptions` has a new public field, `max_memory_mib`: struct literals need it or
  `..Default::default()`.
- `mosaic`, `warp`, `concat` and `filter merge` now treat an input beginning
  with `@` as a file list, so a file named `@name.tif` must be written
  `./@name.tif`.
- WKT2 `Goode Homolosine` (PROJ's uninterrupted `goode`) is refused; it was read
  as `igh`.

### Command line

- `mosaic`, `warp`, `concat` and `filter merge` read inputs from a file list:
  `@FILE` stands for the paths listed in FILE, one per line, as GDAL's
  `--input @filelist.txt` does (#323). MCP tool calls refuse `@FILE`, so that a
  client cannot read a file back through the errors naming its lines.
- `validate_cog` (Rust, Python) and `terrio validate-cog` (and MCP) check that a GeoTIFF is a
  Cloud Optimized GeoTIFF with the checks and messages of rio-cogeo's `cog_validate` (GDAL's
  `validate_cloud_optimized_geotiff.py`), reading only headers and chunk offsets: local files,
  `/vsizip/` paths, and HTTP(S) or S3 URLs by range requests. The command exits with status 1
  when the file is not a valid COG.
- Dataset file operations (`dataset-copy`, `dataset-rename`, `dataset-delete` and
  `dataset-files`) use paths and URLs exactly
  as given, across CLI, Python, JavaScript and MCP. Native filenames and virtual keys with
  edge whitespace are distinct from their trimmed neighbors, so callers must trim pasted
  paths/URLs themselves.

### Point clouds

- PDAL's `filters.hexbin`: the boundary of points on a grid of hexagons (the hexagons with at
  least a threshold of points, as polygons with holes), with its area, density and point
  spacing, and the hexagons with their counts. `terrio filter hexbin` (and MCP) writes them as
  vector datasets, reading the points in chunks; Python's `PointCloud.hexbin` returns PDAL's
  metadata (`boundary` as WKT, `boundary_json`...) with both as layers; JavaScript's
  `PointCloud.hexbin` returns both as a vector dataset; Rust has `pointcloud::filters::hexbin`
  and `HexBinner`. PDAL's options (`edge_length`/`edge_size` or its estimate from
  `sample_size` points, `threshold`, `smooth`, `hole_cull_area_tolerance`, `precision`) and a
  grid `origin`; H3 grids are not implemented. Hexagons, counts and boundaries (smoothed or not)
  are identical to PDAL 2.10's on autzen; points are assigned to hexagons as hexer assigns them
  (a port, attributed in `NOTICE`).
- Reprojection (`terrio convert --t-srs`, `convert_points(t_srs=...)`,
  `PointCloud.reproject`, `append_points`) now transforms `z` when the points'
  CRS and the target CRS both have heights, as PDAL's `filters.reprojection`
  does: vertical units, geoid models and vertical datum transformations apply.
  It previously transformed only `x` and `y`, so 300 ftUS in
  `EPSG:6588+6360` stayed 300 in `EPSG:6588+5703` (now 91.44018 m). The
  vertical CRS a LAS file declares is now part of the CRS reprojected from
  (it was dropped) unless a CRS is assigned with `--a-srs`, and LAS files
  written with GeoKeys record a compound CRS's vertical CRS in
  `VerticalCSTypeGeoKey`. When only the target has heights, `z` is kept and a
  warning says so.

### CRS compatibility

- Transformer construction now checks celestial-body compatibility for all CRS
  pairs, including custom PROJ definitions without IAU identifiers. Different
  known bodies are rejected. When either body is unidentified, semi-major axes
  must agree within 0.7% of the target radius. For example, `+R=1` to `+R=2`, or a
  lunar/custom small sphere to EPSG:4326, now returns an error; matching custom
  figures remain supported.
- Earth datum operations (`+datum`, `+towgs84`, or datum grids) require an Earth
  figure, including for otherwise matching unidentified custom radii. They are
  rejected on planetary/custom small figures rather than interpreted as valid
  Earth shifts. This intentionally also applies without IAU identifiers. There
  is no `PROJ_IGNORE_CELESTIAL_BODY` override in Rust, CLI/MCP, Python or
  JavaScript. Use a CRS on the correct body; changes of arbitrary coordinate
  units should use the applicable CRS unit parameters.
- Geographic WKT2 definitions with west- or south-positive axes now preserve
  those directions and their declared order, including Earth CRSs. They were
  previously treated as ordinary east/north coordinates. This matches GDAL's
  traditional GIS axis strategy; ordinary north/east Earth axes still use
  longitude, latitude order.
- Vertical CRSs without geoid models of their own now use those of the vertical
  CRSs of their datum, as PROJ does. NAVD88 height in US survey feet
  (EPSG:6360) or feet (EPSG:8228) and NAVD88 depth (EPSG:6357, EPSG:6358) go
  through GEOID18 like NAVD88 height (EPSG:5703), in both directions, with the
  unit and direction converted. They previously only converted the unit,
  an error of the geoid undulation (about 21 to 28 m across Texas):
  `EPSG:6318+6360` to `EPSG:6319` at 30 N, 97 W turns 328.0833 ftUS
  (100 m) into 73.4074 m, as PROJ 9.9.0, instead of 100 m.

### Projections

- `+proj=igh` (interrupted Goode homolosine) is computed as PROJ does; it was
  refused. GDAL's WKT1 `Interrupted_Goode_Homolosine`, ESRI's
  `Goode_Homolosine` with `Option` 1 and WKT2 `Interrupted Goode Homolosine`
  are read, and the first is written.
- `+proj=ob_tran` with an `+o_proj` other than `longlat` (a projection on a
  rotated sphere or ellipsoid) is computed as PROJ does; it was refused. The
  pole may be given by `+o_lat_p`/`+o_lon_p`, by `+o_lon_c`/`+o_lat_c`/`+o_alpha`
  or by `+o_lon_1`/`+o_lat_1`/`+o_lon_2`/`+o_lat_2`, for rotated-pole grids too.
  PROJ's WKT2 `PROJ ob_tran o_proj=...` method is read.
- `+proj=qsc` (quadrilateralized spherical cube) is computed as PROJ does, on
  each of the six cube faces and on a sphere or an ellipsoid; it was refused.
  GDAL's and ESRI's WKT1 `Quadrilateralized_Spherical_Cube` and WKT2
  `Quadrilateralized Spherical Cube` are read, and the WKT1 form is written.
- `+proj=healpix` and `+proj=rhealpix` are computed as PROJ does, with
  `+rot_xy` and `+north_square`/`+south_square`; they were refused. On an
  ellipsoid they use the authalic latitude, as PROJ 9.8.1. GDAL's WKT1 (which
  carries the PROJ string), ESRI's `PROJ_healpix` and `PROJ_rhealpix` and WKT2
  `PROJ healpix` and `PROJ rhealpix` are read, and the first is written.
- `+proj=isea` is computed as PROJ 9.8.1 does, with `+orient`, `+azi`, `+lon_0`,
  `+lat_0`, `+resolution` and `+aperture`; it was refused. As in PROJ 9.8.1, the
  inverse is defined for the default grid in its two orientations only, and on an
  ellipsoid the forward takes the geodetic latitude on the semi-major axis while
  the inverse uses the authalic radius. `+mode=di`, `dd` and `hex` (grid
  addresses) are refused. GDAL's WKT1 (which carries the PROJ string), ESRI's
  `PROJ_isea` and WKT2 `PROJ isea` are read, and the first is written.
- WKT2 `PROJ name` methods take only the projection's string-valued parameters
  in the name (`o_proj` for `ob_tran`, `orient` and `mode` for `isea`), and refuse
  `R_C`, `geoc`, `vunits` and `vto_meter` among their PARAMETERs, as they refused
  the figure, datum and units before.

### Warp

- With bilinear, cubic, cubic spline and Lanczos, an output pixel whose source
  pixel under the sample point is nodata (or cut out) is now left unwritten
  (at the output's nodata value, when it has one) for a single-band source too,
  as GDAL does: it took a value renormalised over the valid neighbours, which
  moved the edge of the data about a pixel into nodata areas. Several bands
  already behaved so, with unified nodata.

### Shapefile

- The rings of polygon records can be organized by any of the methods of GDAL's
  `OGR_ORGANIZE_POLYGONS`, chosen with the `ORGANIZE_POLYGONS` open option (`--oo`,
  `VectorOpenOptions::shapefile`) or the `OGR_ORGANIZE_POLYGONS` (or `TERRIO_ORGANIZE_POLYGONS`)
  environment variable. `DEFAULT` groups rings by containment, whatever their winding, so files
  that wind every ring one way keep their holes. `ONLY_CCW` stays the default, as in GDAL. With
  every method, the self-touching rings below are split first, as GDAL 3.13 does.
- In polygon records of several parts, rings that touch themselves at a vertex
  to enclose a hole, which Esri allows, are now split into an exterior and
  holes when read, wherever the stored ring starts, as GDAL 3.13 does (GDAL
  3.12 keeps them as stored). A ring whose loops are not holes (a figure-eight,
  a loop outside the ring, a spike), and a record of a single ring, are still
  read as stored, also as GDAL does. The split rings start at the vertex the
  rings GEOS rebuilds for GDAL start at. The `shapefile-rings` conformance
  suite compares 18 such cases with GDAL.
- A hole whose first vertex lies on the exterior now belongs to that exterior.
  It was read as a polygon of its own.

### Hardening and GDAL parity

- `driver=` and the process-wide allow-lists (`TERRIO_ALLOWED_DRIVERS`) are
  enforced; under them, VRT, STAC, STACIT and Zarr open only when named.
- Every entry point that opens data judges the driver it opens it with against
  the allow-lists before the data is read or downloaded: formats recognised by
  their content or by a file beside them (a Surfer 6 grid under any name, ENVI
  and EHdr data by their `.hdr`), GTI catalogs, the multidimensional, tile
  archive, VRT, TIFF, sparse and point cloud readers, and the GDAL backend.
- Format identification (`identify`) names only drivers the allow-lists allow,
  as GDAL identifies only with its registered drivers, and reads a remote
  file's first 16 KiB through the range reader: cached, and refused from a
  server that ignores ranges for a file over ten times that, as GDAL refuses
  it. The content check (`check_dataset`) reads a dataset only through openers
  that judge its driver, a GeoPackage only with GPKG allowed.
- `terrio.identify_drivers(path)` gives what the allow-lists judge, the drivers
  a file's name and its first bytes point to, beside `terrio.identify`'s format
  identification.
- A format no terrio driver recognises is refused; the `wbraster` and `wbvector`
  fallbacks need `TERRIO_WBRASTER_FALLBACK` or `TERRIO_WBVECTOR_FALLBACK`.
- Zip archives, on raster opens and in the `vsi` functions, JSON documents
  fetched whole and STAC links are limited (`TERRIO_ZIP_MAX_*`,
  `TERRIO_JSON_MAX_SIZE`, same-origin STAC links).
- Outside STAC API paths, a remote file whose name says no format, or one of
  most formats read whole (VRT, netCDF, HDF5, GeoPackage...), is refused after
  its first bytes unless they show a format the read takes under that name.
- Zarr chunks past 1 GiB (Fortran order counting twice) are refused, as in GDAL,
  others decoded no further than they need; Zstandard GeoTIFF chunks, decoded
  by terrio, stop at their size.
- Zarr decimated reads read only picked chunks; windows past memory are errors.
- A Zarr chunk is held once; big ones decode in parallel within half the memory.
- Zarr stores of more than 65,536 bands are refused at open, as in GDAL.
- `zarr_format`, GeoTIFF tile sizes and codecs are checked at open, as in GDAL.
- A compressed GeoTIFF chunk running past the end of the file is an error.
- `validate_cog` refuses a file whose images' tag arrays together take more
  bytes than the file (images pointing to one array), before reading them.
- Raster PMTiles and MBTiles pyramids built a tile row at a time are refused,
  before anything is read, when the process cannot hold what they hold at once
  (each level's rows, the filtered rows, the tiles an MBTiles archive gathers),
  and allocate their rows fallibly: an error, not an abort.
- WhiteIsZero GeoTIFF samples of 8 bits and more are read as stored, as in GDAL.
- Panics in bindings that release the GIL raise `terrio.errors.InternalError`.
- `MEM:::DATAPOINTER=` names open only when `GDAL_MEM_ENABLE_OPEN` allows it.
- WEBP files are read, and written lossless; JPEG files are written with GDAL's
  `QUALITY` and 4:2:0 chroma subsampling.
- GRIB is read by a new pure-Rust reader, in place of the driver of #232, and
  GRIB2 written, as GDAL does.
- Web Mercator to WGS 84 longitudes are GDAL's, bit for bit, in bounded time.
- A remote SRTM tile is known by its name and size from its first request, before
  anything more of it is read (by range); where a tile is recognised by its name
  and size, locally or remotely, the allow-list applies to SRTMHGT.
- GeoTIFF and COG writes carry a color table as GDAL 3.12.1's `CreateCopy` does: a
  single Byte or UInt16 band's.
- Parallel work runs on a thread pool of terrio's own, which survives `fork()`.
- `scripts/build_wheel_manylinux_2_28.sh` builds the Linux wheel for glibc 2.28
  and later without Docker.
- `terrio.rio.MemoryFile` removes its files when it is dropped unclosed, as
  rasterio's leaves nothing.
- The internal mask overviews that `overviews` adds and refreshes keep the tile
  height of the overview they mask in whole tiles, as GDAL writes them. Mask
  overviews smaller than a tile had a `TileLength` that was not a multiple of 16,
  and refreshed or re-added ones short tiles that GDAL failed to read.
