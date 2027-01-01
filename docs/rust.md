# Rust Library

```toml
[dependencies]
terrio = "0.16"
```

The API reference, with an example on each entry point, is on [docs.rs](https://docs.rs/terrio);
`cargo doc -p terrio --open` builds it locally. The crate
documentation opens with a tour of the API. Run snippets that use `?` inside a function
returning `Result<(), terrio::Error>` and finish it with `Ok(())`.

## Opening datasets

```rust
use terrio::Dataset;

let ds = terrio::open("countries.gpkg")?;
match &ds {
    Dataset::Raster(r) => println!("{} x {}", r.raster.cols, r.raster.rows),
    Dataset::Vector(v) => println!("{} layers", v.layers.len()),
}
println!("{}", terrio::info::info(&ds, &Default::default()).to_text());
```

- `terrio::open(path)` detects the format and returns a raster or a vector dataset.
- `terrio::open_raster(path)` returns a `RasterDataset`: a `terrio::Raster` (band-major typed
  pixels, georeferencing, CRS) with its driver and whether nodata is declared.
- `terrio::open_vector(path, &VectorOpenOptions)` returns a `VectorDataset` of `terrio::Layer`s.
- `terrio::list_layers(path)` lists layers without reading features where the format allows.
- `terrio::open_raster_lazy(path)` opens a GeoTIFF or COG by its header; `read_window` decodes only
  the tiles a window touches, from full resolution or an overview. The decoded tiles are cached
  process-wide (64 MiB by default; `TERRIO_CACHEMAX` or `terrio::block_cache::set_max_bytes`), so
  a window read again decodes only the tiles no longer in the cache.
- `terrio::memory` opens datasets from bytes and writes them to bytes.

`RasterDataset::band_nodata`, when nonempty, overrides the shared
`has_nodata` / `raster.nodata` fields, including explicit `None` entries. Read
nodata with `band_nodata(band)` (one-based) or `nodata()` (band 1). To replace it
with one shared value, clear the per-band vector and update both shared fields.

## Raster buffer layout

`RasterData` buffers passed to `Raster::from_data_native` must contain complete bands
one after another: `[band0_plane, band1_plane, ...]`. Within each band, pixels are
row-major, from the top row, with columns varying fastest. For zero-based indices:

```text
index = band * (rows * cols) + row * cols + col
```

The constructor does not deinterleave pixel-interleaved RGB/RGBA input. Convert it
before constructing the raster; see the runnable
[RGBA conversion example](https://docs.rs/terrio/latest/terrio/#raster-buffer-layout)
in the crate documentation.

`LazyRaster::read_window` returns the same band-major layout for both pixel-interleaved
and separate-plane files, at full resolution and at internal or external `.ovr`
overview levels. Use the **returned window's** dimensions in the index formula; output
planes follow the requested band order (band selectors are one-based).
`read_window_f32` and `read_window_f64` also return band-major, row-major values.
For one band, the index is simply `row * width + col`; there is no row/column transpose.
`ops::warp::warp` borrows band-major source rasters and returns a band-major raster,
so a window result can be passed directly as a source without reordering its pixels.
`LazyRaster::read_window` does not retain the dataset mask, so masked-out sample
values may be treated as valid by `warp`. Floating-point window reads apply the mask
as NaN. When the mask is needed separately, use `LazyRaster::read_mask` with the same
window and overview selection. This layout note does not describe a masked-warp workflow.

The in-memory layout is independent of TIFF storage. The current native GTiff writer
used by `write_raster_dataset` defaults to `INTERLEAVE=PIXEL`
(`PlanarConfiguration=1`, chunky). Set
`creation_options: vec![("INTERLEAVE".into(), "BAND".into())]` in `RasterWriteOptions`
for separate planes in multiband rasters (`PlanarConfiguration=2`), or explicitly
request `PIXEL`. Single-band output uses `PlanarConfiguration=1` with either option.
Both choices take the same band-major input buffer; the writer packs it for the file.

## Writing

```rust
let ds = terrio::open_raster("dem.tif")?;
let options = terrio::RasterWriteOptions {
    driver: Some(terrio::formats::RasterDriver::Cog),
    compression: Some("DEFLATE".into()),
    ..Default::default()
};
terrio::write_raster_dataset(&ds, "dem_cog.tif", &options)?;
```

`RasterWriteOptions::overview_resampling` takes GDAL's names, `nearest`, `average`, `rms`,
`bilinear`, `cubic`, `cubicspline`, `lanczos`, `mode` and `gauss`, plus terrio's `min` and `max`
for GeoTIFF overviews. GeoTIFF overviews default to `nearest`. COGs follow GDAL's COG driver: the
`OVERVIEW_RESAMPLING` and `RESAMPLING` creation options come first, and the default is `cubic`
(`nearest` for paletted and complex rasters). COG overviews have GDAL's sizes, down to one that
fits in a tile, and GDAL's pixels: each level is computed from the previous one, as
`GDALRegenerateOverviewsMultiBand` computes it, with nodata, the alpha band (`ALPHA=YES`) and
per-dataset masks weighting the samples as in GDAL, and the masks given overviews of their own.
Row-streamed COG output computes the same pixels, whatever the input row chunk size, without
retaining the whole source image.

A COG written by `LazyRaster::write` from a GeoTIFF with overviews copies them, as GDAL's COG
driver does with its default `OVERVIEWS=AUTO`: the source's levels at its sizes and pixels (and
their masks), with none of the computed overviews' resampling. They are read and written a strip
of rows at a time from a local file to another file; a write over the source file, from memory or
from a remote source holds an unmasked raster and its copied levels whole when they fit in memory
(otherwise, or for a masked source, overviews are computed with a warning and `FORCE_USE_EXISTING`
refuses), and a masked local source whose overviews have no masks of their own is read whole when
it fits in memory, else its overviews are computed (`FORCE_USE_EXISTING` refuses). The `OVERVIEWS` creation option takes GDAL's values (`AUTO`, `IGNORE_EXISTING`,
`FORCE_USE_EXISTING`, `NONE`) and `OVERVIEW_COUNT` keeps the first levels. `write_raster_dataset`
has no source to take overviews from: it computes them, unless the caller supplies them
(`RasterWriteOptions::overview_data`).

`area_matched`, and `area_matched_mode` for classes, are terrio's own (GDAL 3.13 has no
equivalent): overviews of a raster with nodata whose valid cells cover the valid area of the
full-resolution image, where `average` grows it at every level (see
[Formats](formats.md#overviews-that-keep-the-valid-area)). They are written whole, never in rows,
and each band's metadata records what its levels keep:

```rust
let ds = terrio::open_raster("depth.tif")?;
let options = terrio::RasterWriteOptions {
    driver: Some(terrio::formats::RasterDriver::Cog),
    compression: Some("DEFLATE".into()),
    overview_resampling: Some("area_matched".into()),
    ..Default::default()
};
terrio::write_raster_dataset(&ds, "depth_cog.tif", &options)?;
let written = terrio::open_raster("depth_cog.tif")?;
let items = &written.band_metadata[0].items; // OVERVIEW_AREA_RATIOS, OVERVIEW_BASE_VALID_PIXELS
```

Native WebP TIFF output supports pixel-interleaved Byte RGB and RGBA.
`WEBP_LOSSLESS=YES` preserves all samples, including transparent colors;
`WEBP_LEVEL=0..100` controls lossy quality (default 75). Lossy RGBA retains alpha
losslessly, using an uncompressed ALPH chunk; files can be larger than libwebp's
compressed-alpha output. Lossless RGBA preserves RGB under transparent pixels,
which differs from libwebp/GDAL defaults that may discard hidden colors.
Compressed TIFF/WebP bytes are not claimed identical across encoders.
The same codecs and creation options are available in WebAssembly.

`write_vector(&layers, path, &VectorWriteOptions)` writes layers; GeoPackage holds several.
`ops::vector_filter::write_vector_with_mode` appends to or overwrites the layers of an existing
output; GeoPackages are updated keeping their other tables.

Set `VectorWriteOptions::preserve_fid` to copy `Feature::fid` into a GeoPackage's
`INTEGER PRIMARY KEY` column, as `ogr2ogr -preserve_fid` does for explicit IDs.

```rust
let points = terrio::open_vector("points.geojson", &Default::default())?;
let options = terrio::VectorWriteOptions { preserve_fid: true, ..Default::default() };
terrio::write_vector(&points.layers, "points.gpkg", &options)?;
```

IDs must be unique within each layer. Appends also reject IDs already in the
destination layer and use its existing primary-key column name. `signed_fid`
interprets the ID bits as a signed 64-bit SQLite integer, including zero, `-1`
and both limits. GDAL reserves `-1` as its unset-ID sentinel, while Terrio can
copy a stored GeoPackage row ID of `-1`.

The feature ID supplies the key. A case-insensitive attribute with the same name
as the key (`properties.fid` in a typical GeoJSON export) must be a single integer
field. A matching value is represented by the key column. An absent or null value
leaves the feature ID in effect. A different value, incompatible type or ambiguous
field name is an error. Without the option, a newly written layer still uses an
eligible integer `fid` attribute or assigns keys from one in feature order, and
an append continues the existing sequence.

A field named as the key column (ignoring case) that cannot supply the keys, because it is not
an integer field or its values are not unique and non-null, is an error, as GDAL 3.12 refuses to
create it; terrio no longer renames it. Name the key column otherwise with
`VectorWriteOptions::fid_column`, GDAL's `FID` layer creation option (`--lco FID=gpkg_fid`), to
keep such a field by its name and values. A field renamed because its name is taken (by the
geometry column, or an earlier field that differs only in case) is written with a numeric suffix
and reported by `warnings::take`.

The write option uses the IDs present on the `Feature` values. `Feature::fid`
always holds a number, so the writer cannot distinguish reader-generated IDs from
explicit source IDs. The GeoJSON reader substitutes zero-based positions for missing, negative or
non-integer IDs; if any feature has a string ID, every feature uses its position. This can differ
from `ogr2ogr -preserve_fid`, lose explicit numeric IDs in a mixed collection, or produce a
collision with another explicit ID. The writer does not recover those original IDs. To preserve
original IDs, use a reader that exposes them numerically, or supply `Feature::fid` explicitly.
Preservation buffers stream
inputs so arbitrary ID order can be sorted and validated before writing.

## Streams

`terrio::stream` reads and writes vector layers a chunk of features at a time, for layers larger
than memory: `open_layers` gives a `FeatureReader` per layer (an iterator of features, or chunks
with `read_chunk`), `FeatureWriter` writes chunks, `ArrowStream` gives Arrow record batches (an
`arrow_array::RecordBatchReader`), and `convert` combines them with the `ogr2ogr`-style options
(`ops::vector_filter::Translator` applies them chunk by chunk), as `terrio convert` does.

```rust
use terrio::stream::{ConvertOptions, open_layers};

let mut readers = open_layers("buildings.gpkg", &Default::default(), 65536)?;
while let Some(chunk) = readers[0].read_chunk(10_000)? {
    println!("{} features", chunk.features.len());
}
terrio::stream::convert("buildings.gpkg", "buildings.fgb", &ConvertOptions::default())?;
```

Writers whose headers or column types depend on the values (CSV, Shapefile, GeoPackage,
and GeoParquet with integer or date fields) take a `LayerProfile` of all the features, which `convert` computes in a first pass
over the input, so that a streamed file is identical to the one `write_vector` writes.

With the `sqlite` feature, `stream::GpkgLayersWriter::create(path, &schemas)` writes
multiple layers into one GeoPackage without collecting all features in memory.
Call `write(layer_index, &chunk)` in any interleaving, then `finish()` to complete
tables, spatial indexes and metadata. Native builds spill feature rows, spatial-index
entries and SQLite page directories to temporary files, using fixed-size sort buffers
and tree-depth bookkeeping. Schemas with an integer `fid` field
or neither a geometry type nor CRS must use `write_vector` instead. Creation
truncates an existing output; dropping the writer before `finish` leaves it incomplete.

## Arrow

`terrio::arrow` converts layers to and from Arrow record batches with a GeoArrow geometry column
(WKB or native encodings, the CRS as PROJJSON), and reads and writes Arrow IPC streams. The
`arrow-array` and `arrow-schema` versions are re-exported as `terrio::arrow::arrow_array` and
`terrio::arrow::arrow_schema`.

```rust
use terrio::arrow::{ArrowWriteOptions, GeometryEncoding, layer_from_arrow, layer_to_arrow};

let layer = terrio::open_vector("countries.gpkg", &Default::default())?.layers.remove(0);
let options = ArrowWriteOptions { geometry_encoding: GeometryEncoding::GeoArrow, ..Default::default() };
let table = layer_to_arrow(&layer, &options)?; // schema and record batches
let back = layer_from_arrow(&table.schema, &table.batches, "countries")?;
```

## ndarray

With the `ndarray` feature (`features = ["ndarray"]`, off by default), raster pixels are
[ndarray](https://docs.rs/ndarray) arrays, without copying them. A raster's buffer holds its bands
one after the other, each row after row from the top: the standard layout of an array of shape
`(bands, rows, cols)`. The crate is re-exported as `terrio::ndarray`.

```rust
use terrio::{RasterArrayExt, RasterDataset};

let mut dem = terrio::open_raster("dem.tif")?;
let pixels = dem.raster.view3::<f32>()?; // an ArrayView3 of the raster's buffer
for mut band in dem.raster.split_bands_mut::<f32>()? {
    band.mapv_inplace(|z| z * 3.28084); // with rayon: `.into_par_iter()` on the vector
}
let (array, header) = dem.into_array3::<f32>()?; // an owned Array3: the same buffer
let dem = RasterDataset::from_array3(header, array)?; // and back, with the metadata
```

- `RasterArrayExt` views a raster's pixels (`view3`, `view3_mut`) or a band of them (`band_view2`,
  `band_view2_mut`), borrowed or mutable, and splits the bands into mutable views that do not
  overlap (`split_bands_mut`), for threads.
- `RasterDataset::into_array3` (`into_array2` for one band) moves the pixel buffer into an owned
  array and returns the rest of the dataset, a header without pixels; `RasterDataset::from_array3`
  (`from_array2`) moves an array's buffer into a header.
- `LazyRaster::read_window` returns a dataset, which `into_array3` moves into an array, and
  `LazyRaster::read_mask_array2` reads a window's mask (255 for valid pixels, 0 for invalid ones)
  as an `Array2<u8>`.
- `LazyRaster::read_window_array3` and `RasterDataset::read_window_array3` read a window as an
  owned array of `f32` or `f64` values (`FloatElement`), NaN where pixels are invalid (see
  [Floating-point windows](#floating-point-windows)), bands first or last (`BandLayout`):
  `(bands, rows, cols)` or `(rows, cols, bands)`, written in that layout as the pixels are
  converted. `read_window_array2` reads one band as `(rows, cols)`. Bands first, `Float32` pixels
  read as `f32` (`Float64` as `f64`) are converted where they are read, without a second buffer.

```rust
use terrio::{BandLayout, FloatReadOptions, Window};

let mut image = terrio::open_raster_lazy("https://example.com/cog.tif")?;
let window = Window::new(0, 0, 256, 256);
let pixels = image.read_window_array3::<f32>(window, &FloatReadOptions::default(), BandLayout::BandsLast)?;
assert_eq!(pixels.dim(), (256, 256, image.band_count())); // rows, columns, bands
```

Apart from these floating-point reads, which convert pixels as they read them, nothing is copied,
converted, reordered or reallocated, so what would need it fails instead,
giving its input back exactly (`ArrayError`): the type asked for must be the pixels' (`f32` for
`Float32`) and the raster's declared data type, and an owned array must be in standard layout
and own exactly its elements. An array refused is given back with the same buffer, first element
and strides; its axes of length 1 must therefore have strides it can be rebuilt with (those of
construction, slicing, `insert_axis` or permuted axes), others being refused before the array is
taken apart. Nodata pixels keep the nodata value (no NaN is substituted), masks stay separate
arrays, and complex datasets are their stored component bands: each complex band's real parts,
then its imaginary parts. Bands are numbered from 0, as along the arrays' first axis. Reading and
decoding still allocate: the guarantee covers the buffers once read.

## Reading windows lazily

```rust
let mut cog = terrio::open_raster_lazy("s3://bucket/image.tif")?;
println!("{} x {}, overviews {:?}", cog.width(), cog.height(), cog.overviews());
let options = terrio::WindowOptions { bands: vec![1], overview: Some(0) };
let window = cog.read_window(terrio::Window::new(0, 0, 512, 512), &options)?; // a RasterDataset
```

`terrio::validate_cog(path, strict)` checks a Cloud Optimized GeoTIFF, local or remote (read with
range requests, headers and chunk offsets only), with the checks and messages of rio-cogeo's
`cog_validate` (GDAL's `validate_cloud_optimized_geotiff.py`): tiled full resolution and overviews
above 512 pixels, overviews sorted, IFDs first (the main one within 300 bytes), image data from
the smallest overview to the full resolution, no `.ovr` sidecar, no
`KNOWN_INCOMPATIBLE_EDITION=YES`, and a warning for a large image without overviews. Masks are
also checked against GDAL's COG layout (`layout_notes`, which do not affect validity). `strict` makes warnings errors.

```rust
let v = terrio::validate_cog("https://example.com/dem.tif", false)?;
assert!(v.is_valid, "{:?}", v.errors);
```

### STAC items

`terrio::stac_item::create_stac_raster(path, &StacItemOptions)` describes a raster as a STAC 1.1 Item
(`serde_json::Value`), and `create_stac_pointcloud` a point cloud; `write_stac_raster` and
`write_stac_pointcloud` also write it. `stac_item` takes an open `LazyRaster`, `point_cloud_stac_item`
an open `PointCloudReader`. The options' `projection`, `raster`, `eo`, `pointcloud` and `classification` add those
extensions, which are off by default. See [`terrio stac raster`](cli.md#stac-raster) and
[`terrio stac pointcloud`](cli.md#stac-pointcloud).

`terrio::stac_items::create_stac_items` returns the items of several datasets, and `write_stac_items` writes
them to one GeoJSON, NDJSON or STAC GeoParquet file, or to a folder ([the formats](cli.md#stac-outputs)).
Each also returns the datasets that failed. `StacBatch` sets how many are read at once, the URL of the
folder they are published in, and a function told of the progress.

With the `stac-validate` feature (off by default), `terrio::stac_validate::validate_stac(path, &options)`
checks a STAC document against its JSON Schemas, and `validate_stac_document` one in memory, as
[`terrio stac validate`](cli.md#stac-validate) does. Schemas that are not part of terrio are downloaded only with the option `download_schemas`, and
`mask_values` leaves the document's values out of the report. It is
not in the npm package.

### Floating-point windows

`LazyRaster::read_window_f32` and `read_window_f64` read a window as `f32` or `f64` values, band
after band (`(bands, rows, cols)`), NaN where pixels are invalid: the values of GDAL's
`ReadAsArray` into a floating-point buffer, with the pixels its `GetMaskBand` masks set to NaN.
`FloatReadOptions` selects the bands and the overview, as `WindowOptions` does, and with
`unscale` applies each band's scale and offset (`value * scale + offset`, the band's properties or
a netCDF variable's `scale_factor` and `add_offset`), which GDAL and rasterio leave to the caller.
`RasterDataset::read_window_f32` and `read_window_f64` read a dataset in memory alike.

```rust
use terrio::{FloatReadOptions, Window};

let mut sst = terrio::open_raster_lazy("sst.nc")?;
let options = FloatReadOptions { bands: vec![1], unscale: true, ..Default::default() };
let celsius = sst.read_window_f32(Window::new(0, 0, 360, 180), &options)?; // NaN over land
```

Pixels are invalid as GDAL's mask band decides, alpha bands aside (they are read as bands):

- where the per-dataset mask of the level read is 0 (`LazyRaster::read_mask`: an internal mask or
  a `.msk` sidecar; an overview's own mask, else the full-resolution mask sampled by nearest
  neighbour). Such a mask replaces the nodata values, as in GDAL and rasterio: a pixel holding the
  nodata value that the mask marks valid is a number.
- otherwise where a pixel is its band's nodata value (`RasterDataset::band_nodata`), compared in
  the band's own type before any conversion, as GDAL's `GDALNoDataMaskBand` compares it:
  `Float32` and `Float64` values within GDAL's relative tolerance (`ARE_REAL_EQUAL`, a `Float32`
  nodata value rounded to `f32`), NaN for a NaN nodata value, integers equal to the nodata value
  cast to their type (truncated: 1.5 is 1 for a `Byte` band). A value the type cannot hold
  (-9999 for `Byte`, 1e39 for `Float32`) masks nothing.

Pixels already NaN stay NaN and infinities are kept. Valid pixels are rounded once to the nearest
`f32` or `f64`, as GDAL converts them; `f32` holds integers exactly up to 2^24 and `f64` up to
2^53, beyond which `UInt32`, `Int32`, `UInt64` and `Int64` values are rounded, but the nodata
comparison happens before: an `Int32` -2147483646 stays valid next to a nodata value of
-2147483647, although both read as -2147483648 in `f32`. Unscaled values are computed in `f64`,
then rounded to `f32` once. Complex bands are refused.

### Resampled windows

`LazyRaster::read_resampled` reads a window of some bands into an output of another size as GDAL's
`RasterIO` reads it, which `gdal_translate -outsize` and rasterio's
`read(window=..., out_shape=..., resampling=...)` do: from the overview GDAL would choose, the
window rounded to it as GDAL rounds it, then sampled by nearest neighbour (reading only the blocks
holding the sampled pixels) or resampled with the kernels of `RasterIOResampled`, a strip of the
source at a time. `ResampledReadOptions` takes the bands, the window in full-resolution pixels
(possibly fractional), the output size, the resampling (nearest neighbour, bilinear, cubic, cubic
spline, Lanczos, average, RMS or mode) and the overview, as `gdal_translate -ovr` takes it.

```rust
use terrio::ResampledReadOptions;
use terrio::ops::Resampling;

let mut cog = terrio::open_raster_lazy("https://example.com/cog.tif")?;
let options = ResampledReadOptions {
    window: Some((1024.0, 2048.0, 8192.0, 8192.0)),
    size: (512, 512),
    resampling: Resampling::Average,
    ..Default::default()
};
let small = cog.read_resampled(&options)?; // the 512 x 512 overview's tiles, georeferenced
```

Use `WindowSampling::Integer` to match GDAL's nearest-neighbour `RasterIO` with an integer
window. It requires whole-pixel offsets and sizes within the raster and rounds the window
at each overview, including an explicitly selected level. The output georeferencing uses
the requested full-resolution window. `WindowSampling::Fractional` is the default, even
when all four window coordinates are whole numbers.

```rust
use terrio::{ResampledReadOptions, WindowSampling};

let mut raster = terrio::open_raster_lazy("terrain.tif")?;
let options = ResampledReadOptions {
    window: Some((3.0, 5.0, 61.0, 47.0)),
    size: (17, 23),
    ..Default::default()
};
let pixels = raster.read_resampled_with_sampling(&options, WindowSampling::Integer)?;
```

The mask methods also accept the mode through `read_resampled_masks_with_sampling` and
`read_resampled_with_masks_and_sampling`.

- `OverviewSelection::Auto` (the default) chooses as `GDALBandGetBestOverviewLevel2`: when the
  output is smaller than the window, the least reduced axis sets the desired reduction, and full
  resolution then each overview is a candidate below that times 1.2 for nearest neighbour or 1.0
  otherwise (`GDAL_OVERVIEW_OVERSAMPLING_THRESHOLD`), plus 0.1, the search stopping within 0.1 of
  it. Candidates marked `AVERAGE_BIT2*` are excluded individually, for both internal and
  external overviews, following GDAL 3.13.3. Unmarked levels remain eligible. When that is the
  first image of an external `.ovr`, it chooses again among the file's other images, as GDAL's
  band of that image has them as overviews. `AutoOffset(0)` is `Auto` in every resampled read;
  positive `AutoOffset(n)`, `None` and `Level(i)` read a level alone, as `gdal_translate -ovr` does.
  A positive offset beyond the available finer levels, or on an image without overviews,
  falls back to `Auto`.
- Invalid pixels carry no weight: those the level's mask band masks (the dataset's mask, an
  overview's own; an overview without one is all valid, as in GDAL), their band's nodata value
  (NaN for NaN, nothing outside the type's range) or the alpha band of a two- or four-band raster.
  Bands sharing a mask are resampled together by the bilinear, cubic, cubic spline and Lanczos
  kernels, as `GDALDataset::RasterIOResampled` does. Paletted bands are read by nearest neighbour
  with those kernels at full resolution; their average and RMS reads there are refused (GDAL
  averages their colors). Overviews, which GDAL's GeoTIFF reader reports without a color table,
  are resampled like other bands.
- `read_resampled_masks` reads the bands' mask bands the same way, as `GetMaskBand()->RasterIO()`:
  0 for invalid pixels, 255 for valid ones, values between where a kernel resampled them;
  `read_resampled_with_masks` reads both, the nodata masks computed from the pixels read.
- The output's geotransform covers the window at the output's size, its GCPs scaled with it. A
  raster in memory (`LazyRaster::from(dataset)`) is read the same way, without overviews.

Windows past the raster's edges are refused (but for less than an output pixel past its right or
bottom edge, as GDAL's virtual datasets request), as are the methods only warps use (min, max,
median, quartiles, sum), Gauss, and complex bands with methods other than nearest neighbour.

## Bytes in memory

```rust
let bytes = std::fs::read("countries.geojson")?;
let ds = terrio::memory::open_vector_bytes(bytes, "countries.geojson", &Default::default())?;
let fgb: Vec<u8> = terrio::memory::write_vector_bytes(&ds.layers, "countries.fgb", &Default::default())?;
```

## Operations

`terrio::ops` holds the operations behind the commands: `translate`, `warp`, `mosaic` and `vrt` for
rasters; `vector_filter` (with the `sql` parser), `rasterize` and `polygonize`; `dem`, `calc`
(with its expression parser and NumPy-typed evaluator), `proximity` and `sieve`. Each takes an
options struct mirroring the command-line options.

Other modules follow the matching sections of the [CLI reference](cli.md): `ops::{blend,
compare, contour, coverage, coverage_clean, coverage_simplify, edit, fill_nodata, interpolate_na,
layer_algebra, lineref, overview, palette, pansharpen, pipeline, pixel_info, raster_clip,
raster_retile, raster_tile, render, rpftoc, spatial_join, tile_index, topology, update, vector_clip, vector_geom,
vector_grid, viewshed, xyz, zonal}`
and the top-level `dataset_files`, `gpkg_maintenance`, `parquet_metadata`, `inspection`, `catalog`
and `check`. `ops::render::{render_raster, render_vector}` draws a `LazyRaster` or vector
`Layer`s into an RGBA `Image` (`width`, `height`, `rgba`, and `Image::to_png()` for PNG bytes)
from `RenderOptions` (`width`, `height`, `max_size`, `bands`, `colormap`, `stretch`, `attribute`),
reading a `LazyRaster` from the coarsest fitting overview.

`ops::raster_clip::{clip, clip_lazy}` clip a north-up raster as `gdal raster clip` does, from
`RasterClipOptions` (a `ClipExtent` that is a bbox with its CRS or a `vector_clip::ClipRegion`,
`only_bbox`, `allow_outside`, `add_alpha`). `clip_lazy` reads only the window the clip needs from a
`LazyRaster` and returns the result with the source's dataset mask for a rectangle clip. These
need the `vector-ops` feature; `bbox_window` and `vector_bbox_window`, which give the window of a
bbox or of a vector layer's areal features, and `clip_window`, which reads such a window with its
mask and metadata items, do not.

`ops::neighbors::{neighbors, neighbors_to_path}` computes focal statistics (`gdal raster
neighbors`) from `NeighborsOptions` (kernels, `NeighborMethod`s, size, band, output type and
`NeighborsNodata`); the `_to_path` form reads a `LazyRaster` and writes GeoTIFF/COG strips.
`ops::nearblack::{nearblack, nearblack_in_place}` cleans collars (`nearblack`, `gdal raster
clean-collar`) from `NearblackOptions` (colors, `white`, `near`, `max_non_black`, alpha, mask and
`CollarAlgorithm`), returning a `Collar` (the Byte raster and its mask);
`keep_alpha_or_mask` applies clean-collar's defaults. `ops::enhance` computes
`equalization_luts` (or `_from_path`, with GDAL's stored histograms), reads and writes LUT
files with `parse_luts`/`format_luts`, and applies `BandLut`s with `enhance` or
`enhance_to_path` (`gdalenhance`).

`ops::geometry::{centroids, singleparts, vertices}` transforms vector layers while preserving
their CRS and attributes. `ops::footprint::footprint` extracts an exact raster valid-data
footprint with `FootprintOptions` (bands, intersection, optional mask, `singlepart`, and
`attributes: Vec<(String, String)>` for text fields copied to every feature). The Rust
operation does not infer a source path from an in-memory raster; supply a `location`
attribute explicitly when needed. Field names must be nonempty, have no surrounding whitespace, and be unique ignoring case.
`ops::sample::sample` accepts a point layer and a slice of `SampleInput` values, each naming a
raster, a band and an output field. It transforms points into each raster's CRS for sampling,
retains their original geometries, and records missing samples as nulls.
`sample_with_options` additionally accepts `SampleOptions { dst_srs, decimal_places }` to
reproject output geometries after sampling and round only newly sampled numeric fields.
`sample` keeps its existing behavior. These operations are
available in the core crate, including WebAssembly builds, without additional features.

`ops::contour::contour` accepts a raster and `ContourOptions` (interval, exponential or fixed
levels, band, nodata override and optional Z coordinates), returning a line layer with IDs and
elevations, or with `polygons` the multipolygons between consecutive levels with IDs and
lower/upper levels, as `gdal_contour -p`. `ops::contour::contour_lazy` takes a `LazyRaster`
instead and reads the band a strip of rows at a time, giving the same output without holding the
raster (a raster in memory, or a source whose windows differ from its whole read, such as a VRT of
resampled sources, is contoured whole). `ops::contour::contour_to_path` writes the contours to a
file as they are finished, without holding the layer either (formats that cannot be written in
chunks are written whole). `terrio::open_raster_lazy_or_whole` opens a path as the
CLI does: lazily, or whole when the lazy reader refuses it or the path is a `GDAL:` path
(`OpenedRaster::into_lazy` gives a `LazyRaster` either way).
`ops::zonal::zonal_stats` accepts a polygon layer, `ZonalSource`s (a `ZonalRaster` and its
`ZonalBand`s) and `ZonalOptions`. A `ZonalRaster` is an open `LazyRaster` or a path
(`ZonalRaster::Path`) opened only while it is read, so thousands of files stay within the
open-file limit. `ZonalRaster::with_headers` reads the headers of paths, whose `band_count` then
tells the bands to summarize; `zonal_stats` does not read them again. A path is opened and read under the options set for the calling thread
(`config::push_scope`), a driver allow-list among them, on whatever thread reads it.
`ZonalOptions` holds the statistics, pixel inclusion, and optional `dst_srs`
and `decimal_places`. The result retains the
source features and adds statistic fields. Output reprojection occurs after analysis, and
rounding (0–15 decimal places, ties away from zero after binary64 scaling) leaves source
attributes and integer counts intact. `ZonalOptions::fractional` enables coverage fractions;
`ZonalOptions::weights` accepts a `ZonalWeight` (`ZonalWeight::new(lazy_raster, band)`) for weighted statistics.
Weight grids must match every value raster. Fractional counts are Real and are rounded
when requested. See [the formulas and scope](cli.md#fractional-coverage-and-weighting-rasters).
Zones are computed once per distinct grid and shared by every source on it; rasters are read
lazily in strips of block rows, skipping strips without zones.
`ops::sql::query` runs the [documented SQL subset](sql.md), including computed columns,
DISTINCT, grouped summaries, attribute joins and the documented spatial functions,
with strict input-layer lookup. These operations
are also available in the core crate without extra features.

`ops::topology` provides `buffer` (`BufferOptions`), `overlay` (`OverlayOperation`),
`dissolve` (group field names), `validity`, `make_valid` and `clean` (`CleanOptions`). These
pure-Rust operations are included in WebAssembly builds without extra features. Distances
and snap grids use planar source CRS units, including degrees. Overlay and dissolve accept
polygons only; overlay requires matching CRSs. Buffer/overlay/dissolve construct XY geometry;
validity and repair of already-valid features preserve Z/M. See [Vector topology](cli.md#vector-topology)
for null, attribute, ID and collapsed-part handling.

```rust
use terrio::ops::topology::{self, BufferOptions, CleanOptions, OverlayOperation};

let ds = terrio::open_vector("parcels_utm.gpkg", &Default::default())?;
let layer = &ds.layers[0];
let repaired = topology::make_valid(layer)?;
let buffers = topology::buffer(&repaired, &BufferOptions { distance: 100.0, ..Default::default() })?;
let dissolved = topology::dissolve(&buffers, &["zone".into()])?;
let overlaps = topology::overlay(&repaired, &dissolved, OverlayOperation::Intersection)?;
let report = topology::validity(&overlaps);
let cleaned = topology::clean(&repaired, &CleanOptions { snap_grid: 0.01 })?;
```

The commands are also available through the CLI and MCP. Python has `buffer`, `dissolve`,
`make_valid`, `check_geometry`, `layer_algebra` and `spatial_join`; JavaScript has `buffer`, `dissolve`,
`makeValid`, `checkGeometry`, `layerAlgebra` and `spatialJoin`. `overlay` and `clean` have no dedicated binding.

`ops::vector_geom` holds the equivalents of GDAL 3.13's `gdal vector simplify`, `segmentize`,
`convex-hull`, `concave-hull`, `swap-xy`, `set-geom-type`, `combine` and `sort` (see
[Vector geometry commands](cli.md#vector-geometry-commands)). The per-feature operations are
`GeometryOp` values (`Simplify`, `Segmentize`, `ConvexHull`, `ConcaveHull(ConcaveHullOptions)`,
`SwapXy`, `SetGeomType(SetGeomTypeOptions)`, and `MakeValid` and `Clean`, the streamed forms of
`ops::topology::{make_valid, clean}`), applied to a layer with `vector_geom::apply`, or
to layers read and written as streams through `VectorTranslateOptions::geometry_op` (which is
also `ogr2ogr`'s `-simplify`/`-segmentize`). `vector_geom::combine` (`CombineOptions`) and
`vector_geom::sort` (`SortMethod`) take whole layers; `vector_geom::force_to` is OGR's `forceTo`.
The single-geometry algorithms are `ops::simplify::{simplify_preserve_topology, segmentize}`,
`ops::simplify_dp::simplify_douglas_peucker` (`GeometryOp::SimplifyDouglasPeucker`) and
`ops::hull::{convex_hull, concave_hull, concave_hull_of_polygons}`;
`ops::simplify_dp::{simplify_wkb, simplify_wkb_many}` run Douglas-Peucker on WKB, the latter in
parallel over features. They are pure Rust and included in WebAssembly builds.

```rust
use terrio::ops::vector_geom::{self, CombineOptions, ConcaveHullOptions, GeometryOp, SortMethod};

let ds = terrio::open_vector("places.gpkg", &Default::default())?;
let groups = vector_geom::combine(&ds.layers[0], &CombineOptions { group_by: vec!["adm0_a3".into()], ..Default::default() })?;
let hulls = vector_geom::apply(&groups, &GeometryOp::ConcaveHull(ConcaveHullOptions { ratio: 0.3, ..Default::default() }))?;
let simple = vector_geom::apply(&hulls, &GeometryOp::Simplify { tolerance: 0.01 })?;
terrio::write_vector(&[vector_geom::sort(&simple, SortMethod::Hilbert)], "hulls.gpkg", &Default::default())?;
```

```rust
use terrio::ops::{Resampling, translate, warp};

let dem = terrio::open_raster("dem.tif")?;
let o = warp::WarpOptions {
    dst_srs: Some(terrio::crs::SpatialRef::parse("EPSG:32613")?),
    resampling: Resampling::Bilinear,
    ..Default::default()
};
let utm = warp::warp(&[&dem], &o)?;
let o = translate::TranslateOptions { src_win: Some((0.0, 0.0, 512.0, 512.0)), ..Default::default() };
let corner = translate::translate(&utm, &o)?;
```

### Pansharpening

```rust
use terrio::ops::pansharpen::{pansharpen, PansharpenOptions, SpectralBand};
let pan = terrio::open_raster("pan.tif")?;
let rgb = terrio::open_raster("rgb.tif")?;
let spectral: Vec<_> = (1..=3).map(|band| SpectralBand { dataset: &rgb, band }).collect();
let sharp = pansharpen(&pan, &spectral, &PansharpenOptions::default())?;
use terrio::ops::pansharpen::vrt::PansharpenVrt;
let description = PansharpenVrt::from_paths("pan.tif", &[("rgb.tif".into(), 1)], &Default::default())?;
description.write("sharp.vrt")?; // source headers only
let virtual_raster = terrio::open_raster_lazy("sharp.vrt")?;
```

Each `SpectralBand` can reference a separate raster. See [pansharpen](cli.md#pansharpen)
for working types, interpolation, nodata, bit depth and extent handling.

### Viewshed

```rust
use terrio::ops::viewshed::{viewshed, ViewshedOptions};
let dem = terrio::open_raster("dem_utm.tif")?;
let visible = viewshed(&dem, &ViewshedOptions {
    observer_x: 500000.0, observer_y: 4400000.0, max_distance: 5000.0,
    ..Default::default()
})?;
```

`ViewshedMode::Dem` and `Ground` return minimum visible elevation or height above the DEM.
See [viewshed](cli.md#viewshed) for units, curvature, radius cropping and nodata behavior.

### Vector gridding and linear referencing

```rust
use terrio::ops::vector_grid::{vector_grid, GridAlgorithm, VectorGridOptions};
use terrio::ops::lineref::{create_reference, position, LineRefOptions};
let points = terrio::open_vector("stations.gpkg", &Default::default())?;
let grid = vector_grid(&points.layers, &VectorGridOptions {
    algorithm: GridAlgorithm::parse("invdist:power=2:radius=50000:max_points=12")?,
    z_field: Some("temp".into()),
    size: Some((200, 200)),
    ..Default::default()
})?;
let route = terrio::open_vector("path.shp", &Default::default())?;
let stones = terrio::open_vector("mstones.shp", &Default::default())?;
let parts = create_reference(&route.layers[0], &stones.layers[0], &LineRefOptions {
    position_field: "pos".into(), step: 1000.0, ..Default::default()
})?;
let pos = position(&parts, -1.4345, 51.9497)?;
```

`grid_points` grids coordinate arrays directly; `coordinates` and `subline` are the other
lookups. See [vector-grid](cli.md#vector-grid) and [lineref](cli.md#lineref).

### Compare, pixel info and XYZ

```rust
use terrio::ops::compare::{compare, CompareOptions};
use terrio::ops::pixel_info::{pixel_info, PixelInfoOptions, Position, PositionCrs};
use terrio::ops::xyz::{write_xyz, XyzOptions};

let report = compare("reference.tif", "output.tif", &CompareOptions { skip_binary: true, ..Default::default() })?;
print!("{}", report.to_text()); // gdal raster compare's lines
println!("{} difference(s)", report.difference_count());

let mut dem = terrio::open_raster_lazy("dem.tif")?;
let options = PixelInfoOptions { position_crs: Some(PositionCrs::parse("EPSG:4326")?), ..Default::default() };
let info = pixel_info(&mut dem, &[Position::new(-105.5, 39.5)], &options)?;
print!("{}", info.to_text()); // gdallocationinfo's report
write_xyz(&mut dem, &mut std::io::stdout(), &XyzOptions::default())?;
```

`compare_rasters` compares two open `LazyRaster`s (without the binary, RPC and subdataset
comparisons), `pixel_info_layer` queries at a layer's points, and `PixelInfo` prints GeoJSON,
CSV, text and `-valonly` output or builds a point layer. See [compare](cli.md#compare),
[pixel-info](cli.md#pixel-info) and [xyz](cli.md#xyz).

### Vector datasets

```rust
use terrio::ops::concat::{concat, ConcatMode, ConcatOptions, ConcatSource};
use terrio::ops::partition::{partition_to_dir, PartitionOptions, PartitionWriteMode};
use terrio::ops::vector_schema::{export_schema_path, set_field_type, FieldSelector, OgrType};

let ds = terrio::open_vector("countries.gpkg", &Default::default())?;
let sources = vec![ConcatSource { name: "countries.gpkg".into(), layers: ds.layers.clone() }];
let merged = concat(&sources, &ConcatOptions { mode: ConcatMode::Single, ..Default::default() })?;
let typed = set_field_type(&merged[0], &FieldSelector::Name("POP_EST".into()), OgrType::parse("Integer64")?)?;
let options = PartitionOptions { fields: vec!["CONTINENT".into()], ..Default::default() };
let write = terrio::VectorWriteOptions { driver: Some(terrio::formats::VectorDriver::GPKG), ..Default::default() };
partition_to_dir(&[typed], "out", &options, &write, PartitionWriteMode::Create)?;
println!("{}", export_schema_path("countries.gpkg", &[])?.to_json()); // OGR_SCHEMA
```

`ops::concat`, `ops::partition` (`partition` plans the parts in memory, `partition_to_dir`
writes them), `ops::vector_schema` (`set_field_type`, `export_schema`, `export_schema_path`,
`layer_from_schema`, `create`, `parse_field_spec`, `parse_geometry_type`, `OgrSchema`) and
`ops::make_point` are `terrio concat`, `partition`, `set-field-type`, `export-schema`,
`create` and `make-point`; see [Vector datasets](cli.md#vector-datasets).

### Pixel-wise operations

```rust
use terrio::ops::as_features::{as_features, AsFeaturesOptions, PixelGeometry};
use terrio::ops::pixel::{nodata_to_alpha, reclassify, unscale, ReclassifyOptions};
let packed = terrio::open_raster("packed.tif")?;
let physical = unscale(&packed, &Default::default())?; // value * scale + offset, Float32
let rgba = nodata_to_alpha(&terrio::open_raster("landsat.tif")?, &Default::default())?;
let nlcd = terrio::open_raster("nlcd.tif")?;
let groups = reclassify(&nlcd, &ReclassifyOptions { mapping: "11=1;[21,25)=2;DEFAULT=0".into(), output_type: None })?;
let pixels = as_features(&nlcd, &AsFeaturesOptions { geometry: PixelGeometry::Polygon, ..Default::default() })?;
```

`terrio::ops::pixel::Reclassifier` parses and applies GDAL's mapping syntax on its own, and
`mapping_from_file_text` reads mapping files. See [unscale](cli.md#unscale),
[nodata-to-alpha](cli.md#nodata-to-alpha), [reclassify](cli.md#reclassify) and
[as-features](cli.md#as-features).

### Indexed color conversion

`terrio::ops::palette` exposes `rgb_to_palette` with `PaletteOptions`,
`palette_to_rgb`, `attach_palette` and their lazy-source variants. The lazy
variants retain dataset validity masks, while the conversions materialize the
pixels. `parse_color_table`, `color_table_from_bytes` and native
`read_color_table` accept indexed text/QGIS tables or raster palettes. See
[Palette conversion](cli.md#palette-conversion) for channel selection,
quantization settings, supported formats and GDAL differences.

## File management

```rust
use terrio::vsi::{self, CopyOptions, ListOptions, SyncOptions, SyncStrategy};

for e in vsi::list("s3://bucket/prefix", &ListOptions { recursive: true, ..Default::default() })? {
    println!("{} {:?} {:?}", e.name, e.kind, e.size);
}
vsi::copy("data", "s3://bucket/prefix", &CopyOptions { recursive: true, ..Default::default() })?;
let report = vsi::sync("data/", "s3://bucket/prefix", &SyncOptions { recursive: true, strategy: SyncStrategy::ETag })?;
println!("{} copied, {} up to date", report.copied, report.unchanged);
vsi::rename("s3://bucket/old", "s3://bucket/new")?;
vsi::delete("s3://bucket/prefix", true)?;
```

`terrio::vsi` lists, copies, deletes, moves and synchronizes files across local, `/vsimem/`,
S3, Google Cloud Storage, Azure, HTTP and zip/tar locations (see [vsi](cli.md#vsi)).
`vsi::RemoteLister` plans a remote listing without doing I/O, for hosts that send the requests
themselves (WebAssembly's `fetch`).

### Seek-optimized ZIP archives

```rust
use terrio::vsi::sozip::{self, SozipOptions};
let options = SozipOptions { junk_paths: true, ..Default::default() };
sozip::create(&["roads.gpkg", "dem.tif"], "data.zip", &options)?;
let members = sozip::list("data.zip")?;
let validation = sozip::validate("data.zip")?;
sozip::optimize("plain.zip", "optimized.zip", &SozipOptions::default())?;
```

Native outputs use atomic replacement on success. Existing archives are appended to by
`create`; `optimize` requires `overwrite` to replace an output. See the
[supported options and limitations](cli.md#vsi-sozip).

## Coordinate systems

```rust
use terrio::crs::{SpatialRef, Transformer};

let src = SpatialRef::parse("EPSG:4326")?;
let dst = SpatialRef::parse("EPSG:32613")?;
let (x, y) = Transformer::new(&src, &dst)?.transform(-105.5, 39.5)?;
```

## Point clouds

`terrio::pointcloud` reads LAS, LAZ and COPC into columns, writes them and grids them into
rasters: see [Point Clouds](point-clouds.md).

## Native multidimensional arrays

See [Native multidimensional arrays](multidim.md) for scientific groups, named dimensions,
lazy coordinate arrays, time/depth slicing, transposition and netCDF/Zarr numeric snapshots.

## GeoPackage validation

```rust
use terrio::{GpkgValidationOptions, validate_gpkg, validate_gpkg_bytes};
let options = GpkgValidationOptions { full_check: true, ..Default::default() };
let report = validate_gpkg("data.gpkg", &options)?;
let from_bytes = validate_gpkg_bytes(&std::fs::read("data.gpkg")?, &options)?;
assert!(report.is_complete && from_bytes.is_complete);
```

`GpkgValidation` exposes validity, completeness, version, requirement-numbered
errors, warnings and unsupported checks. It serializes validity/completeness as
`valid`/`complete`. The `sqlite` feature is required. See the
[supported checks and limitations](cli.md#geopackage-validation).

## GeoPackage stored tables

```rust
use terrio::gpkg_tables::{GpkgTables, StoredTableLimits, StoredValue};
let db = GpkgTables::open("data.gpkg", StoredTableLimits { max_rows: 1_000_000, ..Default::default() })?;
for table in db.tables() {
    println!("{} ({}): {} columns", table.name, table.kind.name(), table.columns.len());
}
let srs = db.table("gpkg_spatial_ref_sys").ok_or_else(|| terrio::Error::InvalidArgument("no SRS table".into()))?;
let column = srs.columns.iter().position(|c| c.name.eq_ignore_ascii_case("srs_id")).unwrap_or(0);
for row in db.rows(&srs.name)? {
    let row = row?;
    if let Some(StoredValue::Integer(srs_id)) = row.values.get(column) {
        println!("{srs_id}");
    }
}
```

`terrio::gpkg_tables` reads the stored tables of a GeoPackage or any SQLite database apart from
its vector layers and SQL: every table of the schema, and each table's rows as an iterator that
reads them as it goes, their values in SQLite's storage classes (`StoredValue`). `GpkgTables::open`
takes a local, `/vsimem/` or remote path and `GpkgTables::from_bytes` an image in memory;
`StoredRows::new` holds the database through an `Arc` for an iterator that owns it.
`StoredTableLimits` bounds every read. The `sqlite` feature is required. See [the policies and
limits](cli.md#geopackage-stored-tables).

## Features

Every driver is on by default. A program that needs only part of terrio turns the default
features off and names the ones it uses, for a smaller dependency tree, faster builds and a
smaller WebAssembly module. A COG writer, say:

```toml
terrio = { version = "0.16", default-features = false, features = ["geotiff"] }
```

The core, always built, is GeoTIFF and COG (deflate, LZW, PackBits, ZSTD and JPEG), the
raw and ASCII rasters (AAIGrid, EHdr, ENVI, ERS, HFA, RST, SAGA, GSBG, XYZ...), PNG, JPEG, VRT,
STAC, GeoJSON, TopoJSON, Shapefile, KML/KMZ, GML, GPX, CSV, MapInfo, the CRS engine, the
raster operations and the streams; planar vector geometry operations (including
`terrio::ops::topology`) require `vector-ops`. The other drivers and optional operation sets are
features:

| Feature | Default | What it adds |
|---|---|---|
| `geotiff` | on | GeoTIFF and COG: always built, the feature exists so that `features = ["geotiff"]` says what a build needs. |
| `json-order` | on | JSON object keys (GeoJSON properties, fields) in file order; sorted without it. It turns on `serde_json/preserve_order`, which Cargo applies to every crate of your program: leave it out if your own JSON needs sorted keys. |
| `parquet` | on | GeoParquet, the `arrow` module and Arrow streams of vector layers (arrow, parquet). |
| `remote` | on | URLs, `s3://`, `gs://` and `az://` objects, range reads of remote COGs, COPC, PMTiles and Zarr, and datum grids from the PROJ CDN (native builds only). |
| `netcdf-hdf5` | on | NetCDF, HDF5 and HDF-EOS reading, netCDF writing. |
| `hdf4` | on | HDF4 and HDF-EOS2 reading (MODIS products), without dependencies; `terrio::hdf4` opens these files only, for a smaller program. |
| `sqlite` | on | GeoPackage (vector and raster tiles) and SQLite/SpatiaLite. |
| `tiles` | on | MBTiles, PMTiles and MVT, raster and vector (the `tiles` module's archives; needs `sqlite`). |
| `avif` | on | AVIF tiles of tile archives (needs `tiles`). |
| `zarr` | on | Zarr v2 and v3. |
| `jp2` | on | JPEG 2000. |
| `grib` | on | GRIB1 and GRIB2 reading and GRIB2 writing (pure Rust, CCSDS packing with `rust-aec`; JPEG 2000 packing needs `jp2`). |
| `flatgeobuf` | on | FlatGeobuf. |
| `xlsx` | on | XLSX and XLSM workbooks as vector layers and the `terrio::xlsx` workbook model, in pure Rust. |
| `osm` | on | OpenStreetMap PBF and XML. |
| `pointcloud` | on | LAS, LAZ, COPC, EPT, PLY and E57 (the `pointcloud` module). |
| `lerc` | on | LERC-compressed GeoTIFFs, read and written. |
| `jxl` | on | JPEG XL-compressed GeoTIFFs, read (writing needs no feature). |
| `webp` | on | WebP: the WebP raster driver, WebP tiles of GeoPackage, MBTiles, PMTiles and tile folders, and WebP-compressed GeoTIFFs, read and written (image-webp, webp-rust). |
| `crs-fallback` | on | The CRS fallback (wbprojection): projection methods terrio-crs does not implement, GDAL-style WKT and netCDF CF grid mappings built from a CRS's parameters, and loose EPSG identification of WKT and PROJ strings. Without it, those use terrio-crs's EPSG registry alone: the stored WKT is written, and netCDF files carry CRSs other than rotated poles as WKT (`crs_wkt`, `spatial_ref`, beside `long_name`), without CF grid-mapping parameters. Strict EPSG identification (`CrsInfo::from_wkt_strict`) then takes only the code a WKT declares. `raster::CrsInfo::from_wkt_with_policy`, which takes wbprojection's `EpsgIdentifyPolicy`, exists only with it. |
| `vector-ops` | on | Planar vector geometry operations (`geo`, `rstar`, `spade`): `ops::topology` (buffer, overlay, dissolve, validity, repair, clean), `ops::vector_clip`, `ops::layer_algebra`, `ops::spatial_join`, `ops::coverage`, `ops::coverage_clean`, `ops::coverage_simplify`, `ops::hull`, `ops::vector_grid`, `ops::simplify::simplify_preserve_topology`, spatial SQL functions (`ST_Area`, `ST_Centroid`, `ST_Intersects`, `ST_Buffer`), fractional zonal statistics, and smoothed point-cloud hexbin boundaries (`HexbinOptions::default()` sets `smooth: true`). Without it, those modules are omitted and calling them through `ops::vector_geom`, `ops::vector_filter`, `ops::pipeline`, `ops::sql`, `ops::zonal`, or `pointcloud::filters::hexbin` (with `smooth: true`) fails with "built without the `vector-ops` feature". |
| `lzma` | on | LZMA-compressed GeoTIFFs. |
| `hecras` | on | HEC-RAS geometry and plan HDF files as vector layers, read only (the `HECRAS` driver and the `hecras` module, through the `ras-commander-fast-hdf` engine; needs `netcdf-hdf5`). See [HEC-RAS](hecras.md). |
| `gdal` | off | The optional GDAL backend: formats terrio has no driver for, through GDAL (needs GDAL installed). See [the GDAL backend](gdal.md#the-optional-gdal-backend). |
| `ndarray` | off | Raster pixels as `ndarray` arrays, without copying them: views, owned transfers and the masks of lazy reads, with the crate re-exported as `terrio::ndarray`; floating-point windows as owned arrays, bands first or last. See [ndarray](#ndarray). |
| `stac-validate` | off | Validation of STAC documents against JSON Schemas (`terrio::stac_validate`), which are built in with the `jsonschema` crate. `terrio-cli` has the same feature, for [`terrio stac validate`](cli.md#stac-validate). |
| `cad` | on | DWG and DXF, read and written, through acadrust. See [CAD drawings](formats.md#cad-drawings-dwg-and-dxf). |
| `libzstd` | off | Zstandard through the zstd C library, natively, at levels above 4 (the default `zrip` writes them at level 4); GeoParquet `COMPRESSION=ZSTD`, written in every build, then goes through the C library too. |
| `ring-fallback` | off | HTTPS with `ring` (needs a C compiler) on x86-64 and AArch64 CPUs without the features `rustls-graviola` needs; without it, HTTPS on such a CPU fails naming them. See [the architecture notes](architecture.md). Implies `remote`. |

The drivers stay in the API whatever the features (`formats::RasterDriver`,
`formats::VectorDriver`): those a build leaves out are listed as neither read nor written, and
opening or writing their files fails with "built without the `zarr` feature". Modules and types
that belong to one feature (`terrio::arrow`, `terrio::pointcloud`, `terrio::http`,
`terrio::s3`, `tiles::TileArchive`, `terrio::ndarray`, `RasterArrayExt`, `BandLayout`, and the
`vector-ops` operation modules) exist
only with it.

## API stability

terrio is heading for a stable 1.0 API. What to rely on, and the decisions behind it:

- **The data model is `terrio::Raster`, `terrio::Layer`, `terrio::Geometry`,
  `terrio::crs::SpatialRef`, and `terrio::crs::Transformer`.** Rasters are `terrio::Raster`s
  (adapted from `wbraster`, owned in `terrio`), vector layers and geometries are `terrio::Layer` /
  `terrio::Geometry` (adapted from `wbvector`, owned in `terrio`), and CRS definitions /
  coordinate pipelines are `terrio::crs::SpatialRef` / `terrio::crs::Transformer`, re-exported by
  terrio (`terrio::Raster`, `terrio::Layer`, `terrio::Geometry`, `terrio::raster::RasterData`,
  `terrio::vector::Coord`, `terrio::vector::Curve`, `terrio::crs::TransformOptions`...). From 1.0
  on, breaking changes to these types follow semver (major versions only); before 1.0, breaking
  changes are kept minimal and noted in the changelog.
- **Options structs** (`RasterWriteOptions`, `WarpOptions`, `PointReadOptions`...) all implement
  `Default`: build them with `..Default::default()`. New options are added as new fields with a
  default that keeps the old behaviour, which is not considered a breaking change.
- **Enums that grow** (`Error`, `formats::RasterDriver`, `formats::VectorDriver`,
  `formats::Kind`) are `#[non_exhaustive]`: match them with a wildcard arm.
- **Errors** carry a message for display; `Error::Raster` and `Error::Vector` wrap the format
  libraries' errors.
- **Minimum supported Rust version**: 1.90, raised only when needed, never to a release less
  than six months old (see [Contributing](contributing.md#minimum-supported-rust-version)).

## Huge pages

On Linux, terrio's Python package and its `terrio` command allocate through
`terrio::HugePageAllocator`, which advises buffers of 4 MiB or more to use transparent huge pages,
as NumPy does for its arrays. Under the kernel's THP `madvise` mode (the default of some
distributions), a large raster buffer is otherwise backed by 4 KiB pages, with a page fault every
4 KiB on its first write. The library does not choose a program's allocator; a Rust program opts
in with:

```rust
#[global_allocator]
static ALLOCATOR: terrio::HugePageAllocator = terrio::HugePageAllocator;
```

Elsewhere than Linux it is the system allocator. Programs that read JPEG 2000 in WebAssembly need
`terrio::NullSafeAllocator` (below) instead.

## WebAssembly

The library builds for `wasm32-unknown-unknown`, with any features; network access and
temporary files are native only. No C compiler is needed: Zstandard is decoded in pure Rust. JPEG 2000 (the `jp2` feature) works there too, with two settings in the program that is built: the global
allocator `terrio::NullSafeAllocator` (the OpenJPEG port releases null pointers, which the
WebAssembly allocator does not tolerate), and the link flag `-C link-arg=--allow-undefined` for
`wasm32-unknown-unknown`, as in the repository's `.cargo/config.toml` (the port is built as a C
library too, whose C allocator calls terrio defines):

```rust
#[global_allocator]
static ALLOCATOR: terrio::NullSafeAllocator = terrio::NullSafeAllocator;
```

API documentation: [docs.rs/terrio](https://docs.rs/terrio), or `cargo doc -p terrio --open` in
the repository.

## OGC API Features

`open_vector("OAPIF:https://service/collections", &options)` supports read-only
OGC API Features with `VectorOpenOptions::oapif` (`OapifOpenOptions`).
Collection selection, spatial_filter and max_features/skip_features are shared
with other vector sources. The portable `oapif::Reader` exposes bounded
`next_request` / `accept_response` steps; native HTTP and JavaScript fetch use
the same state machine. GDAL 3.13.3 is the behavior reference. See the
[CLI section](cli.md#ogc-api-features) for scope, CRS/axis handling, schema inference and
allocation limits.

## XLSX workbooks

With the `xlsx` feature, `terrio::xlsx::Workbook` creates workbooks or opens
`.xlsx` and `.xlsm` packages for editing. Cell addresses use Excel's A1 notation:

```rust
use terrio::xlsx::{Format, Workbook};

fn main() -> terrio::Result<()> {
    let mut book = Workbook::new();
    book.set_creation_time("2024-01-02T03:04:05Z")?;
    let sheet = book.add_sheet("Summary")?;
    sheet.write("B1", "Quantity", &Format::new().bold())?;
    sheet.write("B2", 9.0, &Format::new().num_format("#,##0"))?;
    book.save("report.xlsx")?;
    Ok(())
}
```

The model supports typed cells, formula expressions with supplied cached values,
styles, merged ranges, row and column dimensions, sheet order and visibility,
views, filters, list validation, hyperlinks, comments and print settings.
[The workbook example](https://github.com/opengeos/terrio/blob/main/crates/terrio/examples/xlsx_workbook.rs) demonstrates
these controls. Formulas are stored rather than evaluated.

`Workbook::open` and `open_bytes` preserve unmodeled XML and package parts,
including charts and macros, when saving edits. Unsupported shared-formula edits
return an error. Opening holds the decompressed package in memory: compressed
input and total decompressed parts are bounded at 8 GiB, each part at 2 GiB,
with additional cell/model memory accounting. These are safety limits rather
than recommended workbook sizes.

`layer(sheet, &XlsxOptions)` projects a sheet into Terrio's vector model;
`add_layer` imports a vector layer’s fields and features, applying only the
`GEOMETRY` option. Layout options are ignored; arrange the returned sheet with
its methods. The layer projection currently serializes and rereads the
workbook, so it has additional memory and processing costs.
