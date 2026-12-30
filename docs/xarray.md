# xarray

`terrio.xarray` brings [rioxarray](https://corteva.github.io/rioxarray/)'s API to terrio, without
GDAL: rasters open lazily as xarray DataArrays, with rioxarray's dimensions, coordinates,
attributes and encoding, and the `.terrio` accessor has rioxarray's `.rio` methods. The API and
parts of the code are adapted from rioxarray, by Alan Snow and the rioxarray contributors
(Apache-2.0, see [Acknowledgements](acknowledgements.md#python-apis)).

```sh
pip install "terrio[xarray]"         # terrio, xarray and dask
pip install "terrio[xarray,zonal]"   # and shapely, for the geometries of zonal cubes
```

```python
import xarray as xr
import terrio.xarray as txr

url = "https://prd-tnm.s3.amazonaws.com/StagedProducts/Elevation/1/TIFF/current/n40w106/USGS_1_n40w106.tif"
dem = txr.open_rasterio(url, masked=True, chunks=True)  # reads the headers only
ds = xr.open_dataset(url, engine="terrio")              # or through xarray's backend

dem.terrio.crs, dem.terrio.transform(), dem.terrio.bounds(), dem.terrio.resolution()
boulder = dem.terrio.clip_box(-105.35, 39.85, -105.15, 40.0, crs="EPSG:4326")  # fetches its tiles only
utm = boulder.terrio.reproject(boulder.terrio.estimate_utm_crs(), resolution=30, resampling="bilinear")
utm.terrio.to_raster("boulder.tif", driver="COG", compress="DEFLATE")
utm.terrio.to_raster("boulder.zarr")                    # GeoZarr
utm.to_dataset(name="elevation").to_zarr("boulder_xarray.zarr")  # georeferencing kept (CF)

merged = txr.merge_arrays([txr.open_rasterio(p) for p in ("a.tif", "b.tif")])
```

The [xarray notebook](notebooks.md) runs these on real data, in Google Colab or locally.

## Code written for rioxarray

`terrio.xarray.register_rio_accessor()` registers the accessor as `.rio` too (unless rioxarray
is imported, whose accessor stays), so that code written for rioxarray runs unchanged once
`rioxarray.open_rasterio` becomes `terrio.xarray.open_rasterio`:

```python
import terrio.xarray as txr

txr.register_rio_accessor()
da = txr.open_rasterio("dem.tif", masked=True)
clipped = da.rio.clip(geometries, crs="EPSG:4326")  # the same object as da.terrio
```

CRSs are `terrio.rio.crs.CRS` objects, terrio's rasterio-compatible CRS class (they compare equal
to `"EPSG:4326"`, EPSG codes and other CRSs). A grid mapping with only CF parameters (no
`crs_wkt` or `spatial_ref`, as Daymet's Zarr) is read as rioxarray reads it through
`pyproj.CRS.from_cf`, to the WKT GDAL writes for it (latitude_longitude, Lambert conformal conic,
transverse Mercator, Albers, Lambert azimuthal equal area, polar stereographic, Mercator 2SP;
others through pyproj when it is installed). Windows are `terrio.rio.windows.Window` (rasterio's
work too); errors have rioxarray's names (`terrio.xarray.exceptions`: `MissingCRS`,
`NoDataInBounds`, `OneDimensionalRaster`...).

## How it works

- **Lazy reads.** `open_rasterio` reads a raster's headers and metadata. Its pixels are an xarray
  `BackendArray` indexed through `explicit_indexing_adapter`: an index or slice of the array
  reads that window of the bands it selects, and nothing else. GeoTIFFs and COGs (local, or
  `https://`, `s3://`, `gs://`, `az://` and GDAL's `/vsicurl/` paths) are read tile by tile, and
  remote ones fetch only the tiles a window needs, with HTTP range requests; JPEG 2000, Zarr and raw-layout
  rasters (ENVI, EHdr, SRTM HGT; remote, only SRTM HGT) are also read by window; other formats (netCDF, ERDAS Imagine...)
  are read into memory when first read.
- **WarpedVRT.** `open_rasterio(terrio.rio.vrt.WarpedVRT(src, crs=..., resampling=...))` opens the
  warped view as rioxarray opens a rasterio `WarpedVRT`: each window you index or each chunk is
  warped from the source window it needs, with the VRT's own nodata, alpha and grid options. One
  chunk is read at a time (the VRT's block cache is not thread-safe); the array cannot be pickled,
  so use dask's threaded or synchronous scheduler. `overview_level` and rasterio's own
  `WarpedVRT` are refused.
- **Dask.** `chunks` (an int, a dict, `True` or `"auto"` for chunks aligned on the file's blocks,
  as rioxarray chooses them) makes dask arrays, with rioxarray's chunks. Reads are thread-safe
  and parallel: each concurrent reader borrows a terrio raster of its own (lazily read files are
  opened again, headers only). Each raster caches the bytes it fetched, so `lock=True` reads
  through a single raster, one chunk at a time, which fetches the tiles chunks share (the bands
  of a pixel-interleaved COG) once. Arrays pickle (paths, not file handles), for dask's process
  and distributed schedulers.
- **Select before stacking.** dask hands a selection down to the read only when the selection
  follows the opened array directly: after `xr.concat` (dask's `concatenate` or `stack`), each
  chunk the selection touches is read whole, then cut. Select the area of interest on each opened
  array first, then concatenate. For a 10 km area over 10 Sentinel-2 dates of 12 bands, opened
  with `chunks=True`, concatenating then selecting fetched 2.57 GB, and selecting then
  concatenating 64 MB, as much as reading each file's window directly. rioxarray's arrays fetched
  the same bytes in that setup.
- **Metadata.** As rioxarray: `band`, `y` and `x` dimensions, coordinates at pixel centres (2-D
  `xc` and `yc` for rotated grids), a `spatial_ref` coordinate with `crs_wkt`, `spatial_ref`,
  `GeoTransform` and the CF grid mapping attributes of the CRS (as `pyproj.CRS.to_cf()` gives
  them, derived here from the CRS's WKT), a `grid_mapping` encoding, tags (dataset and first
  band) as attributes with numbers parsed, `_FillValue`, `scale_factor` and `add_offset`,
  `long_name` from band descriptions, `units`, `AREA_OR_POINT`. `masked=True` masks nodata (or
  alpha) pixels with NaN and moves `_FillValue` to the encoding; `mask_and_scale=True` also
  applies scales and offsets. `overview_level` opens an overview (with GDAL's overview
  geotransform and band metadata), `band_as_variable=True` opens bands as variables.
- **Operations.** `clip_box` and `isel_window` select windows (lazily); `clip` rasterizes the
  geometries with terrio's rasterizer (as `gdal_rasterize`); `reproject` and `reproject_match`
  warp with terrio's implementation of GDAL's warper; `merge_arrays` runs `terrio.rio.merge`.
  A dask array is reprojected lazily, with the pixels of the same array in memory: each chunk of
  the result (`chunks=`, by default the size of the source's) reads the source pixels it needs.
  The bands of a 3-D array are then warped together, in one chunk, unless the array has no nodata
  value and the target's is NaN (the default for floating-point values). A NumPy array is warped
  from the source pixels the result needs, copied once. An array georeferenced by GCPs or RPCs is
  warped as `terrio.rio.warp.reproject` warps it (a dask array is computed first).
  South-up arrays are flipped for the warper and the writers, and back.
- **Writing.** `to_raster` writes with terrio's writers: GeoTIFF (`driver="COG"` for Cloud
  Optimized GeoTIFFs, GDAL creation options such as `compress`, `tiled`, `blockxsize`,
  `predictor`), Zarr (GeoZarr, with `.zarr`), netCDF, PNG and the other formats terrio writes,
  with the CRS, transform, nodata, scales, offsets, band descriptions, tags and the source's
  layout. Dask arrays are computed chunk by chunk into the writer's buffer (`compute=False`
  returns a `dask.delayed`); terrio writers hold the whole output in memory and write the file
  when closed.
- **Zarr.** DataArrays opened or reprojected with terrio keep their georeferencing through
  xarray's own `to_zarr` (the `spatial_ref` coordinate and `grid_mapping`, as rioxarray writes
  them): terrio, rioxarray and GDAL read it back (open with `decode_coords="all"`).
  `to_raster("x.zarr")` writes GeoZarr with terrio's Zarr writer, read by GDAL and rioxarray.
  The store keeps the array's dimension names (`band` or `time`, `y`, `x`), as xarray's `to_zarr`
  does and as well-known stores name them (EOPF, ERA5, CMIP6), and its x and y coordinate arrays
  are named after them (the bands or times have no coordinate array: their values are not
  stored). `dimension_names="Band,Y,X"` gives GDAL's names. When a name of the array's could not
  be used (one that repeats the array's own name, as `x` in `x.zarr`, or one a folder cannot
  take), the store gets GDAL's names; names given with `dimension_names=` are refused instead,
  with the reason.
  An array in memory, or read from a file as it is written, goes to a new store a strip of rows
  at a time (about 64 MB, or one row of chunks or shards when that is larger), so that writing it
  takes little more memory than it already holds.
  A dask array written to a new store is written one block at a time as dask computes it, each
  block to the whole chunks it covers (the dask chunks are rounded to the store's chunk shape,
  the `blocksize` option or 256, or to its shards with `shard_size`), so that peak memory is a
  few blocks; a failed computation removes the store, but a killed process leaves it with the
  chunks written so far (the others read as the fill value; a chunk or shard being written when
  it was killed may be truncated and fail to read), and it must be deleted before the path is
  written again. Overviews (`overview_levels`) are written once the blocks are, each
  from the level above it a strip at a time. Ground control points, RPCs, complex data and
  rotated transforms are written from the whole array. `to_raster(path, region=...)` writes the
  array into the chunks of an existing local store instead, as xarray's `to_zarr(region=...)`
  does, from a dask array block by block (`region` is a dict of the array's dimensions to slices of
  the store, a dimension left out being written whole, or `"auto"`: where the array's grid is in
  the store's). The region starts and ends on chunk boundaries (shard boundaries in a sharded
  store), its end at the array's, and the array has the store's data type, nodata, CRS and grid
  there: anything else is refused before a chunk is written. The store's metadata, coordinates and
  other arrays are not touched, a failed computation leaves the chunks written so far (each chunk is
  written to a temporary file and renamed over the old one, so a failed write leaves the old chunk, except in a folder that takes no new file, where the chunk is written in place and a failed write can cut it short), and the array and the store are
  scaled the same (`scale_factor`, `add_offset` in the array's `encoding`, which is what
  encodes its pixels: one only in its attributes is refused). A store of several rasters is written by the
  path of one array (with `driver="Zarr"`); a store with overviews is refused (they would be
  stale), and so are one whose rows are stored south first, one of booleans, one with a symbolic
  link in its array's directory, one whose 64-bit integer fill value a float cannot hold, and one whose chunks are
  compressed by anything but zlib, gzip, zstd or LZ4. `to_raster(path, append_dim="band")` (the
  array's leading dimension, bands or time) appends the array to the bands of such a store, as
  `to_zarr(append_dim=...)` does, with the same checks (and its name is the store's, case aside, unless the
  store names it `Band`, as terrio and GDAL name any leading dimension): the array covers the store's rows and
  columns, and a last chunk (or shard) that is not full is read back and written again with the
  new bands in it. The new shape is written last, so a computation that fails leaves a store
  that reads as it did (with the chunks it wrote in its files; in a folder that takes no new file, the last chunk is written again in place, and a failed write can cut it short; a process killed between
  two of the metadata documents can leave them out of step); a store without a band
  dimension (as terrio writes a raster of one band), one whose group holds another array with the bands' dimension (a
  coordinate array of the bands, an auxiliary coordinate, another raster of the group), and a
  Zarr v3 group with consolidated metadata are refused, and only the colour interpretation of the bands is
  extended. To append or write a region in an object store, use
  xarray's `to_zarr`; `to_raster` writes new stores there.
- **Icechunk.** The arrays of an [Icechunk](https://icechunk.io/) repository (Zarr with commits, branches
  and tags) are opened by xarray through the `icechunk` package, and `.terrio` then works on them; they
  are written the same way. `terrio.open_raster` and the CLI read a repository too, at the last
  commit of `main` (see [Icechunk](formats.md#icechunk)); xarray also opens other branches, tags and
  commits. The example needs the `icechunk` package, which `terrio[xarray]` does not install:
  `pip install icechunk`.

  ```python
  import icechunk
  import xarray as xr
  import terrio.xarray

  repo = icechunk.Repository.create(icechunk.local_filesystem_storage("dem.icechunk"))
  session = repo.writable_session("main")
  dem = terrio.xarray.open_rasterio("dem.tif").to_dataset(name="dem")
  dem.to_zarr(session.store, consolidated=False)
  session.commit("First version")

  store = repo.readonly_session("main").store  # or tag="v1", or snapshot_id="..."
  dem = xr.open_zarr(store, consolidated=False, decode_coords="all")["dem"]
  dem.terrio.reproject("EPSG:4326").terrio.to_raster("dem_4326.tif")
  ```

## STAC items as a cube

`open_stac` opens STAC items as a lazy Dataset with one variable per asset along `time`, `y` and
`x`, for items whose assets share one CRS and one pixel lattice (the same pixel size, origins a
whole number of pixels apart), such as the Sentinel-2 tiles of one UTM zone. With `dst_crs`, items
in other CRSs are reprojected onto that lattice:

```python
import terrio.xarray as txr

cube = txr.open_stac(
    items,                       # pystac Items or an ItemCollection, or STAC item dicts
    ["red", "green", "nir"],     # one variable each (default: the data GeoTIFF assets)
    geometry=(-105.2, 40.0, -105.1, 40.1),  # bounds, GeoJSON, a GeoDataFrame, a file...
    chunks=True,                 # whole multiples of the COGs' tiles
    masked=True,                 # nodata and uncovered pixels as NaN, left out of the mean
)
cube.red.mean("time").compute()
```

- `geometry` is used before any file is opened: items whose `bbox` misses it are dropped, and the
  cube covers its bounds, aligned to the pixel lattice (without it, the union of the items).
  `crs` is the CRS of a geometry that has none (default EPSG:4326). Pixels outside the geometry
  itself are not masked: use `clip`.
- The grid comes from the items' `proj:code`, `proj:epsg` or `proj:wkt2`, `proj:transform` and
  `proj:shape`; items without them are opened (in parallel, after the footprint filter). One file per asset is
  opened for its data type, nodata value and tile size, and checked against its `proj:*` (the
  other items' metadata is trusted, their data type is checked when read).
- One dask task per variable and chunk reads the windows of the items covering the chunk, fetching
  only the tiles they need. Each item is one time step (one per day with `merge_days`), sorted by
  datetime, with an `id` coordinate. The native data type is kept, nodata is `_FillValue` (pixels no item covers get it,
  or 0), and the CRS is the `spatial_ref` grid mapping.
- `chunks=True` puts one time step in a chunk. For a reduction over time, such as a median, put them
  all in one, `chunks={"time": -1, "y": 1024, "x": 1024}`: a chunk reads up to 8 files at once (or
  `terrio.set_max_threads`, if lower), and the chunks computed at the same time share 16 such reads,
  and up to 48 more while the extra ones hold under 512 MiB.
- When chunks of one time step each, of remote `.tif` or `.tiff` files, are computed, the bytes of
  the next ones are fetched meanwhile: up to 128 chunks, whose pixels take 256 MiB at most, in the
  order dask is expected to read them. When dask computes in other processes or on a cluster, or terrio's
  threads are limited, the next ones are guessed from those read, up to 32 of them. Of a day
  merged by `merge_days`, those are the items that no earlier one overlaps in the chunk, each
  counted as a chunk. Nothing is fetched ahead with `terrio.set_max_threads(1)`.
- `masked=True` masks nodata values (each item's `raster:bands` nodata, else that of the first
  item's file; not alpha bands or internal masks) and pixels no item covers with NaN: integers
  of up to 16 bits become float32, as with `open_rasterio(masked=True)`. `mask_and_scale=True`
  also applies each item's `raster:bands` scale and offset (else those of the first item's
  file), item by item: Sentinel-2's offset changed in 2022.
- `dst_crs` is for an area whose items are in several CRSs, such as Sentinel-2 tiles on both sides
  of a UTM zone boundary: `open_stac(items, ["red"], geometry=area, dst_crs="EPSG:32631")`. It must
  be the CRS of one item at least. The items in it are read as they are (without another
  `resolution`); the others are reprojected
  when computed, each chunk from the window it needs, with `resampling` (default `"nearest"`) and
  the pixels `terrio.rio.warp.reproject` gives for the whole file. Without `geometry`, the cube
  covers all the items; it is lazy, so only the parts selected and computed are read.
- `merge_days=True` makes one time step of the items of each day, such as the tiles of one satellite
  pass, instead of one for each item. The day is the solar day at the cube's centre. Each pixel is
  the first valid one, from the items in the cube's CRS, then from the reprojected ones, in time
  order: each item is read only around the pixels that the ones before left out. A pixel valid in
  none of them is as one no item covers. Without `mask_and_scale`, valid pixels keep their stored
  values, so items of one day should share a scale and offset.
- Bands of several pixel sizes share a cube of the finest ones:
  `open_stac(items, ["red", "swir16", "scl"])` has 10 m pixels, with the 20 m bands enlarged by
  `resampling`: one method (default `"nearest"`), or one per band, `"*"` being the others:
  `resampling={"scl": "nearest", "*": "bilinear"}` keeps the classes of `scl`.
- `like=cube` takes the grid of a DataArray or Dataset: its CRS, pixels, extent and coordinates,
  instead of `geometry`, `crs`, `dst_crs` and `resolution`. Two sensors then share a grid, each
  with its own dates and bands: `landsat = open_stac(landsat_items, ["red"], like=sentinel2)`. The
  grid can be in a CRS that no item is in.
- `resolution` coarser than the items' pixels, such as `resolution=60` for Sentinel-2, reads much
  less: each file is resampled with `resampling` from its coarsest overview whose pixels are not
  larger than that (its full resolution when it has none, or for `"sum"`). A finer one
  upsamples each file. The cube's pixel edges are at whole multiples of the resolution, so cubes of
  different searches line up.
- Without `dst_crs`, an item in another CRS raises an error naming it, and so does, without
  another `resolution`, an item of the cube's CRS that is off the lattice. Items of one band with
  several pixel sizes need a `resolution`. Search URLs are not supported. An item whose
  footprint touches the geometry is checked against the grid even when none of its pixels is in the
  cube. Remote files are read in dask's threads, so their credentials come from the environment
  variables of the process.
- Hrefs are opened as given, with the process's credentials: any local path, URL or bucket those
  credentials reach. Open items from catalogs you trust.

## API

| | Covered |
|---|---|
| `open_rasterio` | `filename` (paths, URLs, `terrio.rio` datasets and `WarpedVRT`s), `parse_coordinates`, `chunks`, `cache`, `lock`, `masked`, `mask_and_scale` (with `_Unsigned`), `default_name`, `decode_times`, `decode_timedelta`, `band_as_variable`, `overview_level`; netCDF extra dimensions and ENVI metadata as coordinates |
| `xr.open_dataset(..., engine="terrio")`, `xr.open_dataarray` | rioxarray's backend options (`mask_and_scale=True` by default), `overview_level`, `open_kwargs`, `drop_variables` |
| DataArray and Dataset `.terrio` | `crs`, `write_crs`, `set_crs`, `estimate_utm_crs`, `grid_mapping`, `write_grid_mapping`, `transform(recalc=)`, `write_transform`, `write_coordinate_system`, `bounds`, `transform_bounds`, `resolution`, `shape`, `width`, `height`, `count`, `x_dim`, `y_dim`, `set_spatial_dims`, `set_attrs`, `update_attrs`, `set_encoding`, `update_encoding`, `isel_window` (`pad`), `slice_xy`, `clip_box` (`crs`, `auto_expand`), `clip` (`crs`, `all_touched`, `drop`, `invert`, `from_disk`), `pad_box`, `reproject` (`dst_crs`, `resolution`, `shape`, `transform`, `resampling`, `nodata`, `chunks`), `reproject_match`, `interpolate_na` (`method`, `engine`), `to_raster` (`driver`, `dtype`, `tags`, `windowed`, `recalc_transform`, `compute`, creation options); Datasets: `vars` |
| DataArray `.terrio` only | `nodata`, `encoded_nodata`, `write_nodata` (`encoded`), `set_nodata`, `pad_xy`, `to_rasterio_dataset` |
| `terrio.xarray` | `open_stac` (`assets`, `geometry`, `crs`, `dst_crs`, `resolution`, `like`, `resampling`, `merge_days`, `chunks`, `masked`, `mask_and_scale`), `merge_arrays`, `merge_datasets` (`bounds`, `res`, `nodata`, `method`, `crs`), `register_rio_accessor`, `set_options` (`export_grid_mapping`, `skip_missing_spatial_dims`), `crs_to_cf`, `exceptions` |

## terrio operations

Beyond rioxarray's API, the accessor runs terrio's raster operations on the array in memory.
Each takes the keyword arguments of the terrio function of the same name and gives what that
function gives on the array written to a file: a DataArray on the same grid, or a
`terrio.Layer` for vector results.

```python
slope = dem.terrio.dem("slope")  # hillshade, aspect, TRI, TPI, roughness...
stats = dem.terrio.zonal_stats("zones.gpkg", stats=["mean", "max"])  # a terrio.Layer
stats.to_geopandas()
classes = txr.rasterize("zones.gpkg", like=dem, attribute="class_id")
```

| | Methods |
|---|---|
| DataArray and Dataset `.terrio`, band by band | `dem`, `sieve`, `proximity`, `fill_nodata`, `reclassify`, `viewshed` |
| DataArray `.terrio`, a `terrio.Layer` | `polygonize`, `contour`, `footprint`, `zonal_stats` (2-D) |
| Dataset `.terrio`, a `terrio.Layer` | `zonal_stats` (2-D variables; columns prefixed with the variables' names) |
| Dataset `.terrio`, a Dataset | `encode_geometry` (DataArrays too), `decode_geometry`: [store a zonal cube](#save-and-open-a-cube) |
| `terrio.xarray` | `rasterize(src, like)`: vectors burnt on the grid of a DataArray or Dataset |

Zones and vectors to burn may be any vector input of terrio's Python API (a path, a `Layer`, a
GeoDataFrame, Shapely geometries, GeoJSON, WKT, bounds...; see
[Vector inputs](python.md#vector-inputs)); geometries without a CRS of their own are in the
array's CRS, as `clip` reads them.

### Interpolating nodata

`interpolate_na(method)` fills nodata pixels from all the others: `nearest` (the default),
`linear` over their Delaunay triangulation, or `cubic` (Clough-Tocher). It runs in Rust and does
not need SciPy. `nearest` keeps the array's data type. `linear` and `cubic` return float64 values
(complex128 for complex data) and leave nodata outside the convex hull of the valid pixels.

```python
filled = dem.terrio.interpolate_na("linear")
same_as_rioxarray = dem.terrio.interpolate_na("linear", engine="scipy")  # with SciPy installed
```

`engine="scipy"` calls `scipy.interpolate.griddata`, as rioxarray does. It returns float64
values for `nearest` too, but arrays that are complex or without valid pixels keep their data type
(without valid pixels, for `linear` and `cubic` as well). The two engines use the same methods, but the pixels of a regular grid are often equally
near, or on one circle, where the nearest pixel and the triangles are not unique, and each engine then makes its own choice. At a single
missing pixel, for example, `linear` averages either its left and right or its upper and lower
neighbours. For `nearest`, Terrio takes the leftmost, then the uppermost, of equally near pixels.
It takes coordinates within a millionth of a pixel of an even spacing as evenly spaced, and pixels
whose width and height differ by less than a billionth as square, so that rounding does not decide.
Coordinates may be in any order. When all the valid pixels are on one line, `linear` and `cubic`
interpolate along it (`cubic` as a natural cubic spline), where SciPy raises an error.

When the nodata value is a number, NaN pixels count as valid, as in rioxarray: they stay, and spread
to the pixels filled from them. `nan_missing=True` fills them too, with either engine.

### Zonal statistics of cubes

On an array with other dimensions than its spatial ones (`time`, `band`...), `zonal_stats`
reduces every 2-D slice and returns a cube indexed by the zones' geometries. They are Shapely
geometries by default, which need Shapely (`pip install "terrio[xarray,zonal]"`):

```python
ndvi = cube.terrio.zonal_stats("zones.gpkg", stats=["mean", "median"])  # (geometry, time, statistic)
ndvi.sel(statistic="mean")  # one time series per zone
ndvi.terrio.crs  # the zones' CRS
```

An array with one extra dimension of length 1 (such as the `band` of `open_rasterio`) is a cube
too, so it no longer gives a `Layer` with `bands=`. Squeeze the dimension first
(`da.squeeze("band", drop=True)`) to keep the `Layer`.

- `geometry`: the zones' geometries, in their own CRS (written as the grid mapping), with
  the zones' attributes as coordinates along it. An attribute named like one of the result's
  coordinates or Dataset variables gets `_2`, `_3`... Duplicate zone geometries remain
  separate rows with a non-unique geometry index; select by position to distinguish them.
  `geometry_format="wkb"` gives them as WKB bytes, without Shapely.
- Then the array's other dimensions, and `statistic`, one entry per statistic.
  Input dimensions or coordinates named `geometry` or `statistic` must be renamed first.
- float32 for float32 data unless `count` or `variety` is requested, then float64
  for every statistic to preserve integer counts above 2**24 (exact through 2**53);
  float64 for other input types. NaN where a zone has no valid pixel (0 for `count`, `variety`
  and `valid_fraction`).
- A Dataset gives one such variable per spatial variable, sharing `geometry`.

`valid_fraction` is the share of each zone, from 0 to 1, that valid pixels cover: masked pixels and
the part of a zone outside the array are missing from it. It leaves out the dates that saw too
little of a zone:

```python
stats = cube.terrio.zonal_stats("zones.gpkg", stats=["mean", "valid_fraction"])
seen = stats.sel(statistic="valid_fraction", drop=True)
ndvi = stats.sel(statistic="mean", drop=True).where(seen > 0.5)  # (geometry, time)
```

The share of each class of a land-cover map is the `mean` of a `category` dimension of 0/1
layers. It gives `frac_V` for every class V (with `fractional=True`, the covered area of V over
the covered valid area), with no class to name in `stats`; float32 layers agree with `frac_V`
to float32 rounding (1.5e-8 on NLCD). Mask the pixels that are not valid, non-finite values
included, or `lc == cat` counts them as 0:

```python
import numpy as np

classes = [11, 21, 41, 42]  # or np.unique of the map
cat = xr.DataArray(classes, dims="category", coords={"category": classes})
nodata = lc.terrio.nodata
valid = np.isfinite(lc) & (True if nodata is None else lc != nodata)
onehot = (lc == cat).astype("float32").where(valid)  # (y, x, category)
share = onehot.terrio.zonal_stats("zones.gpkg", stats=["mean"], fractional=True)
share.sel(category=41)  # share of class 41 in each zone; a time dimension works the same way
```

One value per zone from several dates can be computed in three orders, which differ where pixels are
masked on some dates. Choose by what should count equally:

```python
stats = cube.terrio.zonal_stats("zones.gpkg", stats=["mean", "count"])
mean, count = (stats.sel(statistic=name, drop=True) for name in ("mean", "count"))

mean.mean("time")  # each date, however few of its pixels are valid
(mean * count).sum("time") / count.sum("time")  # each valid pixel of each date

composite = cube.mean("time", keep_attrs=True)  # each place, however often it was seen
composite.terrio.zonal_stats("zones.gpkg", stats=["mean"])  # a terrio.Layer
```

For a zone of 100 pixels, all at 0.8 on a clear date and only 10 of them valid, at 0.2, on a cloudy
one, they give 0.5, 0.75 and 0.77. For one value per month, write
`resample(time="MS").mean()` for `mean("time")` and `resample(time="MS").sum()` for each
`sum("time")` in the first two. Medians and quantiles of all the
pixels of all the dates cannot be computed from those of each date.

Pixels of a grid in degrees cover less ground towards the poles, so a plain mean over a zone counts
high latitudes too much. Weight each pixel by the cosine of its latitude:

```python
import numpy as np

area = np.cos(np.deg2rad(cube.y)).broadcast_like(cube.isel(time=0, drop=True))
means = cube.terrio.zonal_stats("zones.gpkg", stats=["weighted_mean"], weights=area)
```

For a zone from the equator to 60° N, the mean latitude is then 26.9° and not 30° (26.97° on the
WGS 84 ellipsoid, whose pixels' areas the cosine follows to within about 1%).

Options: `stats`, `all_touched`, `fractional`, `layer`, `batch_bytes` and `weights`, a 2-D
DataArray on the cube's grid for `weighted_mean`, `weighted_sum` and `weighted_stddev`, the
same for every slice (unused without them); its nodata or non-finite weights make a zone's
weighted statistics NaN, as a weighting raster does. The cube is reduced a
few slices at a time (whole dask chunks of its first other dimension), holding about
`batch_bytes` (512 MiB by default): only the strips holding zone pixels are read, and of a dask
array only the chunks near a zone are computed, each once. Variables of a Dataset on one grid
are read in one dask computation.
A chunk larger than `batch_bytes` warns. Sorted statistics budget the complete values of
zones open at the same time,
including overlapping zones, temporary bins, ranks and fractional sorting pairs.
Input reads and retained values are estimates, excluding the result, zone index and
allocator overhead; `batch_bytes` is not a hard process memory limit.
The same budget applies to 2-D variables in mixed Datasets.

Limits: the zones are rasterized once per grid and strip height, and their geometries held
in memory; the result is held in memory (zones × slices × statistics); strips never cross a
dask chunk edge, so chunks
of very uneven heights (or a prime common height) give strips of a few rows, which reads the
same data in more, smaller pieces. Weights that vary along the cube's other dimensions (one per
date) are not supported; reduce each slice with its own weights.

#### Save and open a cube

xarray cannot store these geometries, Shapely or WKB ones. `encode_geometry` replaces them by the
arrays of a CF-1.8 polygon container, in a Dataset that `to_zarr`, `to_netcdf` or an Icechunk store
takes; `decode_geometry` gives the cube back, its values still lazy (with WKB bytes for
`decode_geometry("wkb")`, which does not need Shapely):

```python
ndvi.rename("ndvi").terrio.encode_geometry().to_zarr("ndvi.zarr")
ndvi = xr.open_zarr("ndvi.zarr").terrio.decode_geometry()["ndvi"]
```

`decode_geometry` also opens the Zarr cubes of [`terrio zonal-stats`](cli.md#zonal-stats), whose
zones have the same layout; other CF stores may leave out arrays it needs. The geometries keep x and y only; exterior rings are written anticlockwise
and holes clockwise; a multipolygon of one part comes back as a polygon. A zone with an empty
geometry is refused. xarray writes a null text attribute as `""` and an integer one with nulls as
float64.

#### Other operations

The other raster operations support two or three dimensions and compute dask arrays first;
`zonal_stats` also supports cubes with any number of dimensions. Pixels masked
on read (`masked=True`) go back to terrio with the file's nodata value. Floating-point results
come back masked, with the nodata value in the encoding.

## Agreement with rioxarray

`scripts/compare_xarray_with_rioxarray.py` runs every check twice, with rioxarray 0.23 (rasterio
1.5, GDAL 3.12) and with `terrio.xarray`, and compares the results with
`xarray.testing.assert_identical` (dimensions, coordinates, values with NaNs, attributes, the
`spatial_ref` coordinate and its attributes), the encodings (`_FillValue`, `dtype`,
`scale_factor`, `add_offset`, `grid_mapping`, `preferred_chunks`, `rasterio_dtype`) and dask
chunks. Files written by `to_raster` are read back by rioxarray, terrio and rasterio; reads of
files served over HTTP count the bytes fetched by each library. It covers synthetic GeoTIFFs
written by GDAL (uint8 RGB with nodata and descriptions, int16 with scale, offset and overviews,
float32 with NaN nodata, uint16, float64), the real files of `terrio-data` (DEMs with NaN,
-999999, -inf and -32768 nodata, multiband Landsat, COGs with overviews, four USGS 3DEP tiles to
merge, NAD83, UTM, Web Mercator and Albers CRSs) and the 3DEP COG on Amazon S3. The pytest suite
(`python/tests/test_xarray_vs_rioxarray.py`) runs the same checks when rioxarray is installed.

With the real files and the remote COG, 257 checks:

| Section | Checks | Identical | Identical but the CRS's WKT text | Within tolerance | Differ |
|---|---|---|---|---|---|
| open (default, masked, mask_and_scale, chunks, overviews, band_as_variable, engine) | 130 | 122 | 8 | 0 | 0 |
| isel and sel (slices, steps, points, fancy indexing) | 12 | 10 | 2 | 0 | 0 |
| windows read over HTTP (bytes fetched) | 11 | 8 | 3 | 0 | 0 |
| properties and metadata writers | 15 | 15 | 0 | 0 | 0 |
| clip_box and clip | 25 | 22 | 3 | 0 | 0 |
| pad_box and pad_xy | 9 | 8 | 1 | 0 | 0 |
| reproject and reproject_match | 33 | 13 | 0 | 20 | 0 |
| merge_arrays and merge_datasets | 3 | 1 | 2 | 0 | 0 |
| to_raster (read back by rioxarray, terrio and rasterio) | 13 | 13 | 0 | 0 | 0 |
| Zarr (xarray's to_zarr, GeoZarr) | 2 | 1 | 0 | 1 | 0 |
| interpolate_na (`engine="scipy"`) | 3 | 3 | 0 | 0 | 0 |
| remote COG | 1 | 0 | 1 | 0 | 0 |
| **all** | **257** | **216** | **20** | **21** | **0** |

- **The CRS's WKT text.** For two of the GeoTIFFs (the NAD83 3DEP tiles, an Albers CRS stored as
  ESRI WKT), terrio writes the CRS's WKT differently from GDAL (`298.257222101` against GDAL's
  `298.257222101004` for GRS 1980's inverse flattening, other names): the CRSs are the same, and
  so are the CF attributes but the ones derived from the text (`inverse_flattening`, names).
  Everything else is identical.
- **Within tolerance.** Reprojections compute GDAL's suggested output grid with terrio's
  arithmetic: transforms agree to 1e-15 (relative), which moves pixel-centre coordinates by as
  much; with nearest-neighbour resampling, pixels are identical. Bilinear and cubic kernels sum
  their weights in another order than GDAL (values within 1e-9, relative; integer outputs within
  float rounding of x.5 can round either way, by 1) and, next to nodata pixels, GDAL's warper
  renormalizes weights differently (under 1% of the pixels of rasters with nodata).
- **Bytes fetched.** A window read over HTTP fetches only the tiles it needs: 0.4 to 1.6 MB of 6
  to 52 MB files, within 15% of what GDAL fetches; opening fetches 0.13 MB of headers (GDAL:
  0.02 MB). With dask, each concurrent reader opens the file again (headers only) and caches its
  own tiles, so the four band chunks of a pixel-interleaved Landsat COG fetch a window's tiles
  four times (2.8 MB, against 0.64 MB for GDAL, whose block cache is shared); with `lock=True`,
  reads go through one raster and fetch them once (0.66 MB).

## Subdatasets, GCPs and RPCs

A file of subdatasets (netCDF, HDF5, Zarr groups) opens as rioxarray opens it: a Dataset of its
variables, one per shape (a list of Datasets when their shapes differ), filtered with `group=` and
`variable=` as rioxarray filters them, the file's global attributes on the Dataset and each
variable's own on its array, with `time` and other netCDF dimensions as coordinates. The
netCDF reader gives GDAL's metadata (`NC_GLOBAL#...`, `var#attr`, `NETCDF_DIM_*`, band items),
values outside a variable's `valid_range` read as nodata, and packed variables' scales and
offsets, as GDAL reads them.

Images georeferenced by ground control points or RPCs open without `x` and `y` coordinates, their
GCPs and RPCs stored in the grid mapping variable as rioxarray stores them (`get_gcps`,
`write_gcps`, `get_rpcs`, `write_rpcs`); `to_raster` writes them back, rows as they are, and
`reproject` warps through the GCPs or the RPCs (with GDAL's `RPC_*` options, such as
`RPC_HEIGHT` or `RPC_DEM`), as rioxarray does. An image with both (ICEYE quicklooks) is warped
through its GCPs, as GDAL picks them, where rioxarray passes both to rasterio, which refuses
them.

```python
from terrio.xarray import open_rasterio

ds = open_rasterio("ESACCI-SOILMOISTURE-L3S-SSMV-COMBINED-20200101000000-fv09.1.nc")  # sm, flag, t0...
sm = open_rasterio("soil.nc", variable=["sm", "flag"])
grd = open_rasterio("https://iceye-open-data-catalog.s3.amazonaws.com/.../ICEYE_..._GRD.tif")
grd.terrio.get_gcps()                     # 100 ground control points
utm = grd.terrio.reproject("EPSG:32633", resolution=50)
```

On an ESA CCI soil moisture netCDF (8 variables), ICEYE GRD (GCPs, a 1 GB COG read by window) and
quicklook (RPCs) images, every variable, coordinate and attribute, the GCPs and RPCs, the files
`to_raster` writes and a reprojection through the GCPs are identical to rioxarray's.

## Differences

- Only the CF convention is written (`convention="CF"`); Zarr `proj:` and `spatial:` attributes
  are read.
- Metadata of formats other than GeoTIFF comes from terrio's readers: tags, band descriptions,
  block shapes (`preferred_chunks`) and `.aux.xml` statistics of netCDF, Zarr, JPEG 2000 or
  GeoPackage rasters can differ from GDAL's; pixels, coordinates and CRSs are the same. Over
  HTTP, terrio does not read `.aux.xml` sidecar files.
- terrio writes north-up or south-up grids, not rotated ones. Writers other than GeoTIFF do not
  store band scales and offsets: `to_raster` warns when it would lose them.
- `clip` also takes a GeoDataFrame or GeoSeries, a vector file path, Arrow data or a terrio
  `Layer` (each with its own CRS), a GeoJSON Feature or FeatureCollection, a single geometry,
  WKT, or `(xmin, ymin, xmax, ymax)` bounds; rioxarray takes an iterable of geometries.
- `clip(from_disk=True)` of an overview clips in memory. `estimate_utm_crs` knows the WGS 84,
  NAD83 and NAD27 UTM zones. Complex data types are not supported.
