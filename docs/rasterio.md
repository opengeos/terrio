# Coming from rasterio

`terrio.rio` is a rasterio-compatible API on top of terrio. Typical rasterio scripts switch with
an import change:

```python
import terrio.rio as rasterio
from terrio.rio.windows import Window

with rasterio.open("dem.tif") as src:
    profile = src.profile
    dem = src.read(1, window=Window(0, 0, 512, 512), masked=True)

profile.update(count=1, compress="deflate", predictor=2)
with rasterio.open("dem_x2.tif", "w", **profile) as dst:
    dst.write(dem.filled() * 2, 1, window=Window(0, 0, 512, 512))
```

`from rasterio.x import y` becomes `from terrio.rio.x import y`. See [Not covered](#not-covered)
for missing APIs and [Agreement with rasterio](#agreement-with-rasterio) for differences in
results, including resampling near nodata pixels.

Band indexes start at 1, transforms
are `affine.Affine` objects, windows are rasterio's (fractional
offsets and sizes included), reads of datasets with nodata (or an alpha band) give masked arrays,
and errors are rasterio's (`RasterioIOError`, `CRSError`, `WindowError`...), raised for the same
misuse.

The API is rasterio's, designed by Sean Gillies and the rasterio contributors; several of
terrio.rio's algorithms are adapted from rasterio's code (BSD-3-Clause, see
[Acknowledgements](acknowledgements.md#python-apis)).

It needs only NumPy and [affine](https://github.com/rasterio/affine) (installed with terrio);
`terrio.rio.plot` uses matplotlib when it is installed.

## How it works

- **Reading.** GeoTIFFs and COGs, local or remote (`https://`, `s3://`, `gs://`, `az://`, GDAL's
  `/vsicurl/` and `/vsis3/`), are read lazily by window: opening reads the headers, a read
  decodes (and for remote files fetches) only the tiles it needs. JPEG 2000 files (Sentinel-2
  bands) are read the same way, as GDAL's JP2OpenJPEG driver reads them: their resolution levels
  are the overviews, and a window decodes only the tiles, precincts and code blocks it covers.
  Reads at a lower resolution go through the overviews as GDAL's would, with GDAL's choice of
  overview and its nearest-neighbour arithmetic. Average and RMS on paletted bands use the
  selected level's colors and return the closest palette index on the core read path.
  Reads using PAM nodata overrides, explicitly opened overview levels, subclass hooks or
  other fallback conditions still resample palette indices numerically. Out-of-range integer
  conversions of palette nodata are unsupported for Average/RMS. Other windowed formats terrio
  supports (such as Zarr, GeoPackage tile pyramids named by `.gpkg` paths or `GPKG:` selectors
  (remote ones of at most 256 KiB, and larger remote ones whose tile table lacks an exact tile-key
  index, are read whole),
  GRIB, local ENVI, local ERDAS Imagine, local non-interlaced PNG and local 8-bit baseline and
  progressive JPEGs with one or three components and integer sampling ratios)
  also open as window sources, while formats
  without a lazy window reader (such as ASCII grids, GeoPackage gridded coverages, remote PNG/JPEG,
  interlaced PNG and CMYK/YCCK JPEG) are read whole when opened. A numeric netCDF variable or HDF5
  dataset named by a local or remote file with a recognized netCDF or HDF5 extension (extensionless
  files open by content and decode whole) or by an explicit `NETCDF:`/`HDF5:` subdataset name (a
  remote file is read by range requests; one the window reader does not open is downloaded once per
  open; with GDAL built, eligible failures fall back to GDAL, which downloads it again, while
  resource refusals are terminal) is read by window, from the chunks or
  rows a window covers, except that VRT and STAC sources opened under an eager budget skip the
  window opener and decode eligible variables whole, a full-extent all-bands natural-order window
  uses the whole decoder, user-block files opened through the HDF5 driver on targets other than
  Unix and Windows (such as WASI) are read whole at open so the byte-backed copy is not retained,
  the netCDF window opener delegates to the ordinary open path on targets without Unix or Windows
  positional file storage (such as WASI, without guaranteeing that netCDF-4 files open natively
  there), and complex,
  pixel-interleaved, geolocated, half-float, and other layouts
  `docs/formats.md` lists are read whole (while unsupported inputs it lists, such as numeric scalar
  datasets, are refused by the native reader at open, with an eligible GDAL fallback when built).
- **Georeferencing.** Rotated and south-up transforms are read and written (a GeoTIFF
  `ModelTransformationTag`, as GDAL writes them) and warped as GDAL warps them; GCPs (GeoTIFF tie
  points) are read and written, and warped with GDAL's GCP transformers: a homography from 4 or 5
  GCPs, a polynomial of order 1 to 3 (`MAX_GCP_ORDER`) or thin plate splines
  (`SRC_METHOD=GCP_TPS`), as `gdalwarp` does; `transform.xy`, `rowcol` and `GCPTransformer` work
  with GCPs. RPCs are read (the GeoTIFF `RPCCoefficientTag`, `_RPC.TXT` and `.RPB` sidecars) and
  written, and used as GDAL's RPC transformer uses them: `RPCTransformer` (with rasterio's
  `rpc_options`: `RPC_HEIGHT`, `RPC_HEIGHT_SCALE`, `RPC_DEM`, `RPC_DEMINTERPOLATION`,
  `RPC_DEM_MISSING_VALUE`, `RPC_DEM_SRS`, `RPC_PIXEL_ERROR_THRESHOLD`, `RPC_MAX_ITERATIONS`),
  `transform.xy`/`rowcol` with RPCs, `xy`/`index` with `TransformMethod.rpcs`, and
  `warp.reproject(..., rpcs=...)`, `calculate_default_transform(..., rpcs=...)` and `WarpedVRT`
  (a dataset without a transform is warped by its GCPs, else its RPCs, or by its RPCs with
  `SRC_METHOD="RPC"`), with the same coordinates and pixels as rasterio. `ALLOW_BALLPARK`,
  `ONLY_BEST` and `PROMOTE_TO_3D` reach the warp and `calculate_default_transform` too; as in
  rasterio, an option GDAL does not know is ignored. `COORDINATE_OPERATION` is refused: terrio has no
  equivalent of it.
- **Metadata.** Profiles, tags, band descriptions, scales, offsets, units, color interpretation,
  color tables, block shapes, overviews and mask flags are read from the TIFF tags as GDAL reads
  them (`GDAL_METADATA`, `GDAL_NODATA`, `TIFFTAG_*` items, the `IMAGE_STRUCTURE` domain), and from
  `.aux.xml` sidecars. Under `TERRIO_DISABLE_READDIR_ON_OPEN=EMPTY_DIR` (or
  `GDAL_DISABLE_READDIR_ON_OPEN=EMPTY_DIR`), in the environment or an `Env`, the `.aux.xml`,
  `.ovr`, `.msk`, world and RPC files of a local dataset are not read, and `files` lists none of
  them, nor a `.hdr` other than the header of an ENVI or EHdr raster. For options with aliases,
  the innermost `Env` mentioning either name wins over outer environments and process
  variables. Within one scope, the `TERRIO_` name has priority. `None` or a blank scoped value
  unsets the logical option, including values supplied through its other alias.
- **Worker processes.** A dataset opened for reading can be pickled, which rasterio's cannot: it is
  sent to another process, such as a worker of a PyTorch `DataLoader`, as its path and open
  options, and opened again there, with the `Env` of that process. A `WarpedVRT`, a dataset in
  memory, one being written and a closed dataset are refused.
- **Writing.** Writers (`w`, `w+`, `r+`) hold their pixels in memory and write the file when
  closed: incremental and windowed writes work in any order. Rasters larger than
  `TERRIO_RIO_IN_MEMORY_LIMIT` bytes (512 MB by default) keep their pixels in a temporary file
  next to the output instead, mapped in memory, and GeoTIFFs are then written in rows of blocks
  (`terrio.GeoTiffWriter`), without the raster in RAM. The temporary file has no name (on
  Windows, it is opened to be deleted once closed), so that it goes with the process however
  that ends, and it holds only the blocks written: blocks never written are nodata (or 0)
  without that value being written to the file when it is created, or read back from it when
  the GeoTIFF is written in rows.
  Such a GeoTIFF opened in mode `w` does not wait for that: when its windows come from the top
  down, overlapping or not, each row of blocks is compressed and written once it is complete and a
  window starts below it, to a file beside the output (`<output>.tmp-<id>`) that takes the
  output's place when the dataset is closed. Tags, a mask, a color table or overviews can still be
  set after the pixels. Windows in another order, such as whole bands one after the other or a
  return to rows already written, use the temporary file as above, and so do `w+` and `r+`, COGs,
  remote outputs, complex samples, `SPARSE_OK` and `NBITS`. A process killed before the dataset
  is closed leaves the `.tmp-<id>` file behind.
  `shutil.copy` writes such a GeoTIFF, and a
  COG, from its source as it writes them, a row of a COG's tiles at a time, the COG's overviews
  computed as the rows come, without an unbounded source array or temporary pixel staging file.
  Taller source blocks are read in slabs of up to 16 MiB (at least one output tile row), aligned
  to source and output rows when that fits, then fed to the COG writer one tile row at a time.
  Whole-image strips taller than an output tile row are split into at least two reads; smaller
  images can fit in one bounded slab. A JPEG 2000 source, whose reads keep none of the tiles
  they decode, is read in whole rows of its tiles by every copy, held or written in rows, so
  that each tile is decoded once. When the slab budget holds less than a row of tiles, a copy
  reads one row at a time if that row holds no more than the block cache (`TERRIO_CACHEMAX`,
  64 MiB by default) in the source's type or the copy's, whichever is wider: a larger block
  cache lets a copy hold a larger row of tiles, never more than one. Other blocks or row
  alignments exceeding the slab budget, rows of JPEG 2000 tiles larger than the block cache,
  and a JPEG 2000 of one tile larger than 1024 pixels, which reports blocks of at most
  1024 x 1024 pixels, may
  still be decoded repeatedly. Streamed output is published only after writing succeeds, and
  copying onto a symlink or hardlink of the source is refused. An unrelated destination symlink
  is replaced with the completed output file; its former target is left unchanged.
  A source's dataset mask is read with its pixels, in the same rows, and written with them. A
  mask that fails to read raises `RasterioIOError`, as pixels that fail to read do, in every copy,
  held or written in rows, and from `dataset_mask` and `read_masks`. `RasterioIOError` and
  terrio's `TerrioIOError` are both `OSError`s: code that catches the core's `TerrioIOError` around
  a copy or a mask read should catch `OSError`.
  A copy whose source has overviews a COG copies, or that is compressed with JPEG, WebP, LERC or
  JPEG XL, or whose mask goes to a `.msk` sidecar (`GDAL_TIFF_INTERNAL_MASK=NO`), holds the
  source's pixels and mask until it is written, as a smaller GeoTIFF does. A copy whose source
  fails to read leaves its destination as it was, held or written in rows: an existing file
  keeps its content, and no file is left where there was none.
  GeoTIFFs are written with GDAL's
  layout for the profile: strips or tiles (`tiled`, `blockxsize`, `blockysize`), pixel or band
  interleaving, compression (`lzw`, `deflate`, `zstd`, `packbits`) with predictors 2 and 3,
  photometric RGB and alpha bands as GDAL defaults to them, tags, band metadata, color tables,
  overviews (`build_overviews` with `nearest`, `average`, `rms`, `bilinear`, `cubic`,
  `cubic_spline`, `lanczos` or `mode`, and terrio's `min` and `max`) and GDAL's internal mask
  (`write_mask`, a 1-bit mask image read back by GDAL as a per-dataset mask). With
  `rasterio.Env(GDAL_TIFF_INTERNAL_MASK=False)`, or in formats without internal masks (ENVI...),
  the mask goes to GDAL's `.msk` sidecar instead (a tiled Deflate GeoTIFF flagged
  `INTERNAL_MASK_FLAGS_1=2`, with the dataset's overviews), and an `r+` update keeps it there;
  `.msk` sidecars of local files are read as per-dataset masks, their overviews included (not
  under `GDAL_DISABLE_READDIR_ON_OPEN=EMPTY_DIR`, as GDAL). `driver="COG"` writes a Cloud
  Optimized GeoTIFF whose overviews are GDAL's COG driver's, pixel for pixel: the same levels
  (`overview_count`), and the same resampling (`overview_resampling` or `resampling`, by default
  `cubic`, `nearest` for paletted rasters). A COG takes no `photometric` option: three Byte bands,
  or four compressed with WebP, are red, green and blue by default, and any other color
  interpretation set on the dataset, or copied by `shutil.copy`, is kept, as it is by an `r+`
  update. With `sparse_ok=True`, a GeoTIFF leaves out each block whose pixels are all nodata (or 0
  without nodata) in every band the block holds: every band, or, with `interleave="band"`, its own.
  Its offset and byte count are 0, and it reads as nodata (or 0). Above the in-memory limit, an
  `.aux.xml` left beside the path by an earlier file is kept: when it gives a band another nodata,
  every block is written, with a warning, as it is with a lossy compression (JPEG, WebP unless
  lossless, LERC with a `MAX_Z_ERROR` above 0). A COG writes every tile, and warns that it does.
  A new dataset reports the color interpretation its file reads back when none is set, unless the
  file has another number of bands: a four-band WebP whose alpha band is opaque everywhere is
  written, and reads back, as three-band RGB; an MBTiles archive reads back as four bands, and a
  PMTiles archive as the bands of its tiles, which carry an alpha band. For a
  GeoTIFF or a COG it is the GeoTIFF writer's, which `photometric` and `alpha` change; the other
  writers take neither option and go by the number of bands. A JPEG 2000 file of three or four
  bands is red, green and blue (the fourth undefined), of one or two gray, and of more undefined;
  a PNG is gray, gray and alpha, RGB or RGBA, and a WebP RGB or RGBA; Zarr bands are undefined
  but a single one, gray, and GRIB bands undefined; other formats are gray, then undefined.
  Setting the reported interpretation back keeps the file's color space: a JPEG 2000 file of
  three or four bands stays sRGB, and with the last of four bands made alpha it is sRGB with an
  opacity channel.
- **Raster type.** A GeoTIFF's raster type is read as the `AREA_OR_POINT` tag and written back:
  a PixelIsPoint raster (`AREA_OR_POINT=Point`, read from a file or set with `update_tags`) stays
  PixelIsPoint in every GeoTIFF and COG write, `shutil.copy` and `r+` update, its tie point the
  centre of pixel (0, 0) and its transform unchanged. The raster type needs a CRS, the dataset's
  or its GCPs': without one, the raster is written PixelIsArea, with a `UserWarning`. Other
  formats store no raster type.
- **Nodata.** Each band's nodata value is read, from the file or an `.aux.xml` sidecar (where GDAL
  keeps per-band values); GeoTIFFs hold one value for all bands, so a writer given different
  values writes the last band's, with GDAL's warning.
- **Operations.** `features.rasterize`, `features.shapes`, `warp.reproject`, `vrt.WarpedVRT` and
  `merge.merge` run terrio's implementations of GDAL's algorithms (`gdal_rasterize`,
  `gdal_polygonize`, the warper); `merge` and `mask` follow rasterio's own Python algorithms.

## API

| Module | Covered |
|---|---|
| `rio.open` | modes `r`, `r+`, `w`, `w+`; paths, `pathlib.Path`, URLs, file objects, `MemoryFile`; creation options as keywords; for writing, the driver of the extension when none is given (`driver_from_extension`: `JP2OpenJPEG` for `.jp2`), and the names of JPEG 2000 drivers for terrio's `JP2` |
| datasets | `name`, `mode`, `closed`, `driver`, `width`, `height`, `count`, `shape`, `dtypes`, `nodata`, `nodatavals`, `crs`, `transform`, `bounds`, `res`, `profile`, `meta`, `indexes`, `block_shapes`, `block_windows`, `block_window`, `overviews()`, `tags()`, `update_tags`, `descriptions`, `set_band_description`, `colorinterp`, `colormap`, `write_colormap`, `scales`, `offsets`, `units`, `set_band_unit`, `mask_flag_enums`, `compression`, `interleaving`, `photometric`, `read` (`indexes`, `window`, `out`, `out_shape`, `resampling`, `masked`, `boundless`, `fill_value`, `out_dtype`), `read_masks`, `dataset_mask`, `write` (`indexes`, `window`, masked arrays), `write_mask`, `sample`, `index`, `xy`, `window`, `window_transform`, `window_bounds`, `build_overviews`, `statistics`, `stats`, `checksum`, `lnglat`, `close` |
| `rio.crs` | `CRS.from_epsg`, `from_string`, `from_wkt`, `from_proj4`, `from_dict`, `from_user_input`, `from_authority`; `to_epsg`, `to_authority`, `to_wkt`, `to_string`, `to_proj4`, `to_dict`; `is_geographic`, `is_projected`, `is_valid`, `linear_units`, `linear_units_factor`, `units_factor`; equality with CRSs, strings and codes |
| `rio.transform` | `Affine`, `from_origin`, `from_bounds`, `from_gcps`, `array_bounds`, `rowcol`, `xy` (affine transforms, GCPs or RPCs, with `rpc_options`), `AffineTransformer`, `GCPTransformer`, `RPCTransformer` (context manager, `close`, `closed`), `get_transformer`, `guard_transform`, `IDENTITY` |
| `rio.windows` | `Window` (`from_slices`, `round_offsets`, `round_lengths`, `round`, `crop`, `toslices`, `toranges`, `intersection`), `from_bounds`, `bounds`, `transform`, `intersection`, `union`, `intersect`, `crop`, `evaluate`, `subdivide`, `get_data_window`, `round_window_to_full_blocks` |
| `rio.features` | `rasterize` (`replace` and `add`, `all_touched`, `out`, `dst_path`), `shapes` (mask, 4/8 connectivity), `geometry_mask`, `geometry_window`, `bounds`, `is_valid_geom`, `sieve`, `dataset_features` |
| `rio.warp` | `reproject` (arrays, bands, datasets; rotated, south-up, GCP and RPC sources, with GDAL's transformer options; every resampling but `gauss`; binary `src_alpha`/`dst_alpha` bands, and masked arrays warped with their mask as an alpha band, as rasterio does), `calculate_default_transform` (bounds, GCPs or RPCs), `aligned_target`, `transform`, `transform_bounds`, `transform_geom` |
| `rio.merge` | `merge` (`bounds`, `res`, `nodata`, `dtype`, `indexes`, `method` first/last/min/max/sum/count or a function, `target_aligned_pixels`, `masked`, `dst_path`) |
| `rio.mask` | `mask` (`crop`, `pad`, `all_touched`, `invert`, `filled`, `nodata`, `indexes`), `raster_geometry_mask` |
| `rio.vrt` | `WarpedVRT` (`crs`, `transform`, `width`, `height`, `resampling`, `tolerance`, `src_nodata`, `nodata`, `dtype`, `add_alpha`, `src_alpha`, `dst_alpha`, `init_dest_nodata`, `warp_mem_limit`; sources georeferenced by a transform, GCPs or RPCs): GDAL's implicit overviews and read paths; the source is read by the windows each warped region needs; with `Resampling.sum`, a reduced read of the whole VRT (any of its bands) is warped into the buffer's grid from the source overview its implicit overview is warped from, each overview pixel counted for the source pixels it stands for, so that the sum estimates the source's total (as `terrio.warp`'s, see [Warp source overviews](cli.md#warp-source-overviews); a source opened with `overview_level` counts its pixels the same way; give a floating-point `dtype`, as a `uint16` VRT stores 65535 for any larger sum), while a reduced read of a window can take an implicit overview or resample the VRT's pixels, so its sum is not the source's: for its total, read the window at full size; a `sum` read whose source window would exceed `TERRIO_WARP_SUM_MAX_BYTES` (4 GiB by default) raises `ResourceLimitError` |
| `rio.io` | `MemoryFile`, `ZipMemoryFile`, `DatasetReader`, `DatasetWriter` |
| `rio.control`, `rio.rpc` | `GroundControlPoint`; `RPC` (`to_dict`, `to_gdal`, `from_gdal`); datasets' `gcps` and `rpcs`, read and written |
| `rio.shutil` | `exists`, `copy` (paths or datasets, creation options), `copyfiles`, `delete` |
| `rio.stack` | `stack` (`bounds`, `res`, `nodata`, `dtype`, `indexes`, `resampling`, `target_aligned_pixels`, `use_highest_res`, `masked`, `dst_path`, `dst_kwds`), as `rio stack` |
| `rio.env`, `rio.session` | `Env` (GDAL options and credentials become the environment variables terrio reads; others are accepted and ignored), `AWSSession`, `GSSession`, `AzureSession` |
| others | `rio.plot` (`show`, `show_hist`, `reshape_as_image`...), `rio.errors`, `rio.enums`, `rio.dtypes`, `rio.coords.BoundingBox`, `rio.profiles.DefaultGTiffProfile`, `rio.sample`, `rio.band`, `rio.pad` |

## Agreement with rasterio

`scripts/compare_rio_with_rasterio.py` runs every check twice, with rasterio 1.5 (GDAL 3.12) and
with `terrio.rio`, and compares the results: arrays bit for bit, masks, profiles, tags,
transforms, windows, CRSs, polygons. It covers synthetic rasters, real files of `terrio-data`
(GeoTIFFs and COGs of several data types, multiband Landsat, DEMs with nodata, a palette raster,
other formats), a remote COG, and five rasterio documentation examples run unchanged but for the
import (`scripts/rio_examples`: reading, windowed reading and writing, reprojection, masking by a
polygon, merging tiles), whose output and files are compared. The pytest suite
(`python/tests/test_rio_vs_rasterio.py`) runs the same checks when rasterio is installed.

With the real files and the remote COG, 160 checks give 128 identical results, 17 within
tolerance and 15 known differences:

| Result | What |
|---|---|
| identical | metadata of every GeoTIFF (profile, tags, band metadata, masks' sources, blocks, overviews, color tables); full, windowed, fractional-window, masked, boundless and out-of-range reads; masks; reads at lower resolution through overviews and upsampled (nearest); `out_dtype`; `sample`, `index`, `xy` and window helpers; files written by `terrio.rio` read back by rasterio (12 profiles, with windowed writes, tags, band metadata, color tables, overviews, `r+` updates) and files written by rasterio read by `terrio.rio`; `MemoryFile`; `features.rasterize` (polygons, lines, points, holes, `all_touched`, `add`), `geometry_mask`, `geometry_window`; `features.shapes` (identical polygons and values, compared as sets); `warp.reproject` with nearest neighbour; rotated and south-up files, GCPs (written, read, `xy` and `rowcol` with GCPs), RPCs, internal masks (tiled, striped, `r+`) and per-band nodata from sidecars; `shutil` and `stack`; `WarpedVRT` reads; `merge` (every method and option); `mask`; the remote COG; CRS helpers, transforms and windows |
| within tolerance | coordinates transformed by terrio's projection code and PROJ, and the output grids of `calculate_default_transform` and `WarpedVRT` (reprojections of rotated, south-up and GCP sources included), differ in the last digits (relative 1e-15), and so do statistics (sums in another order); `reproject` with bilinear, cubic and Lanczos kernels differs next to nodata pixels (under 1% of pixels); overviews built with `average` and `mode` differ by 1 on a few pixels (GDAL's rounding and tie-breaking) |
| known differences | Reads resampled with bilinear, cubic or average kernels (`out_shape` with `resampling`) can differ next to nodata pixels because of GDAL 3.12's masked convolution and floating-point rounding. Palette Average/RMS on fallback paths (PAM nodata, explicitly opened overviews and subclass hooks) still resamples indices numerically. With a `-inf` nodata, rasterio's boundless masked read masks nothing (terrio.rio masks the pixels outside). GDAL warps a VRT window in its own chunks, so its windowed reads differ from its full reads on 0.01% of pixels (terrio.rio cuts windows from the full warp). GDAL identifies an EPSG code in an ESRI `.prj` where terrio keeps the WKT (the same CRS). |

Run it with:

```sh
pip install rasterio shapely
python scripts/compare_rio_with_rasterio.py ../terrio-data --remote --output report.md
```

## The `rio` command line

`terrio-rio` (also `python -m terrio.rio`, installed with terrio) is rasterio's `rio` command line
run with `terrio.rio`: the same commands, options, defaults and outputs, without rasterio's GDAL
dependency. It is not named `rio`, so that it does not shadow rasterio's when both are installed.

```sh
terrio-rio info dem.tif --indent 2                 # metadata as JSON, as rio info prints it
terrio-rio info dem.tif --crs                      # one item: --count, --shape, --bounds, --res...
terrio-rio bounds *.tif --collection               # GeoJSON bounding boxes, in WGS 84 by default
terrio-rio clip dem.tif part.tif --bounds "-105.6 40.2 -105.4 40.4" --geographic
terrio-rio convert b04.tif b04_8bit.tif --dtype uint8 --scale-ratio 0.0625 --co compress=deflate
terrio-rio merge n40w106.tif n39w106.tif n40w107.tif merged.tif --res 0.001 --method max
terrio-rio warp dem.tif utm.tif --dst-crs EPSG:32613 --res 30 --resampling bilinear
terrio-rio calc "(/ (- (read 2 1 'float32') (read 1 1 'float32')) (+ (read 2 1 'float32') (read 1 1 'float32')))" b04.tif b08.tif ndvi.tif -t float32
echo "[-105.5, 40.5]" | terrio-rio sample dem.tif
terrio-rio overview dem.tif --build 2,4,8 --resampling average
terrio-rio edit-info dem.tif --nodata -9999 --tag source=Copernicus --description elevation
```

The commands are `blocks`, `bounds`, `calc`, `clip`, `convert`, `create`, `edit-info`, `env`,
`gcps`, `info`, `insp`, `mask`, `merge`, `overview`, `rasterize`, `rm`, `sample`, `shapes`,
`stack`, `transform` and `warp`, with rasterio's options (`terrio-rio COMMAND --help` lists them),
and the global options `-v`, `-q`, `--aws-profile`, `--aws-no-sign-requests` and
`--aws-requester-pays`. Inputs may be local files or URLs (remote COGs are read by window). The
arguments are parsed with the standard library's `argparse` rather than click, so the error
messages are worded differently; the exit statuses are click's (2 for a usage error, 1 when a
command fails).

`calc` evaluates rasterio's snuggs expressions with its own parser: `read`, `take`, `asarray`,
the operators (`+ - * / & | < <= == != >= >`, `not`, `truth`), `map`, `partial`, `reduce`,
keyword arguments (`:axis 0`), Python builtins and the methods of NumPy arrays (`(mean (read
1))`, `(astype (read 1) 'float32')`), and `sieve`. Where terrio has no equivalent the command
says so and fails: `calc`'s `fillnodata`, `env --gdal-data` and `--proj-data` (terrio uses
neither GDAL nor PROJ), `--gdal-version`; `env --formats` lists terrio's drivers. These
differences remain:

- `overview` cannot save the resampling method in the `rio_overview` metadata domain (terrio
  writes the default domain only), so `--ls` reports it as `unknown` and `--rebuild` uses
  `--resampling`.
- `overview --build` (and any command opening a file for update) on a COG: GDAL refuses to update
  the COG layout unless `IGNORE_COG_LAYOUT_BREAK` is set; terrio.rio rewrites the file.
- `merge` and `stack` with `--resampling cubic` (and other kernels) differ next to nodata pixels,
  as the API's resampled reads do (see above).
- Coordinates projected by terrio (bounds, blocks, shapes in WGS 84, `transform`) differ from
  PROJ's in the last digits.

`scripts/compare_rio_with_rasterio.py` runs every command twice, with rasterio's `rio` and with
`terrio-rio`, with the same arguments, and compares the exit statuses, the outputs (JSON field by
field, GeoJSON geometries as sets) and the files written, read back by rasterio pixel by pixel
(metadata, bands, masks, overviews): on synthetic rasters (sections `rio cli`), and with
`--remote` on public COGs, Copernicus GLO-30 DEM tiles and the bands of a Sentinel-2 L2A scene,
read over HTTP or downloaded (sections `rio cli, public COGs`; set `TERRIO_RIO_CLI_DATA` to a
directory to keep the downloads).

## Not covered

- Per-band masks in `.msk` sidecars (per-dataset ones are read and written), and the overviews
  of internal masks: an overview's internal mask is the full-resolution mask sampled by nearest
  neighbour (a `.msk` sidecar's own overviews are read).
- `reproject` with partially transparent alpha (values between 0 and the alpha maximum), which
  GDAL blends by density, and a masked 16-bit array into an unmasked destination (GDAL reads its
  mask as a 255/65535 density): both raise rather than differ.
- The `gauss` resampling in `reproject` (reads, overviews and `build_overviews`
  support it), WKT2 output, and the RPC transformer's `RPC_FOOTPRINT`: terrio does not implement
  them. An `RPC_DEM` is read whole into memory, with its horizontal CRS only: GDAL moves the
  heights of a DEM in a compound CRS (a geoid) to the ellipsoid (`RPC_DEM_APPLY_VDATUM_SHIFT`),
  terrio takes them as they are (and refuses a compound `RPC_DEM_SRS` unless
  `RPC_DEM_APPLY_VDATUM_SHIFT=NO`). For valid CRSs, `CRS.to_dict(projjson=True)` uses pyproj
  when installed (returning `{}` if pyproj cannot export the CRS); otherwise terrio writes
  PROJJSON for CRSs supported by its native exporter, and raises `CRSError` for unsupported
  cases rather than returning PROJ parameters.
  rasterio's `GCPTransformer` with `tps=True` gives coordinates a few centimetres from GDAL's
  own thin plate splines (which terrio's match, as `gdalwarp -tps` does).
- Lossy GeoTIFF codecs: JPEG in YCbCr decodes as GDAL decodes it; LERC, LZMA and JPEG XL chunks
  are decoded, with parity against GDAL not measured.
- `r+` rewrites the file (overviews are rebuilt from the updated pixels, where GDAL keeps the old
  ones), every block of it: the blocks a sparse GeoTIFF left out are written, as nodata (or 0).
  COG writes stream row by row, except COGs with an internal mask, copied source overviews,
  explicit overview factors, and compressions other than NONE, LZW, DEFLATE, ZSTD and PACKBITS,
  which are written from the whole raster, as are GeoTIFFs with overviews.
- Band-level color tables only on band 1, as terrio's raster model holds them.
- Custom openers (`opener=`).
