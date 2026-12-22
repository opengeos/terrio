# terrio for R

Raster and vector I/O and core spatial operations for **R**, built on the
pure-Rust [`terrio`](https://terrio.dev) engine with
[`savvy`](https://github.com/yutannihilation/savvy). No GDAL, PROJ or GEOS
installation is needed. Behaviour follows GDAL.

This package is experimental and its API may change before the first release.

## Features

- Read and write rasters (`tr_raster()`, `tr_write()`), including Cloud Optimized
  GeoTIFF, with lazy window reads (`tr_read_window()`) and overviews.
- Read and write vectors (`tr_vector()`): GeoPackage, FlatGeobuf, GeoJSON,
  Shapefile, GeoParquet and the other formats `terrio` supports by default.
- Open, lazily slice/transpose, and convert multidimensional scientific datasets
  (`tr_multidim()`, `tr_isel()`, `tr_slice()`) across Zarr v2/v3, GeoZarr, NetCDF,
  and HDF5.
- Read remote HTTP(S) and cloud object storage (`s3://`, `gs://`, `az://`)
  datasets lazily by byte range across COG, GeoParquet, FlatGeobuf, Zarr, and
  PMTiles, with network statistics, `/vsicurl/` cache control, and prefix-scoped
  HTTP options (`tr_network_stats()`, `tr_set_path_specific_option()`).
- Exchange vector layers via GeoArrow C Data Streams and Arrow IPC
  (`tr_to_arrow()`, `tr_from_arrow()`).
- Reproject (`tr_warp()`, `tr_transform_points()`), crop and mask
  (`tr_clip()`), sample pixel values (`tr_sample()`), zonal statistics
  (`tr_zonal_stats()`), terrain products (`tr_dem()`) and interpolated missing
  pixels (`tr_interpolate_na()`).
- Convert to and from `terra` and `sf` (`as_terra()`, `as_sf()`, `as_terrio()`).

## Installation

For now the only supported install is from a full checkout of the `terrio`
repository, because the package builds the engine from `crates/terrio`. It needs
Rust (`rustc >= 1.90.0` and `cargo`) and R (`>= 4.2.0`):

```sh
R CMD INSTALL r
```

`install_github(subdir = "r")`, R-universe and CRAN packages are not available
yet.

The package builds the engine with `parquet`, `remote` (on native builds), `zarr`,
`netcdf-hdf5`, `flatgeobuf`, `tiles`, `webp`, `crs-fallback` and `vector-ops`,
keeping the build self-contained. Enabling `remote` also compiles the PROJ
datum-grid transport, which stays off by default unless `TERRIO_NETWORK=ON` or
`PROJ_NETWORK=ON` is set; saving a URL-backed object with `saveRDS()` keeps the
source URL verbatim (including query-string credentials) for `readRDS()`.
Formats and codecs behind other optional
features, such as LZMA, LERC, JPEG 2000, JPEG XL and AVIF compression, GRIB, and
point clouds, give a "built without the ... feature" error. To include
some, name the engine's features in `SAVVY_FEATURES` when installing, for example
`SAVVY_FEATURES=terrio/lzma,terrio/lerc R CMD INSTALL r`.

## Quick start

```r
library(terrio)

m <- outer(1:64, 1:64, function(i, j) sin(i / 8) * cos(j / 8) * 1000)
r <- tr_raster(m, ext = c(xmin = -100, ymin = 18, xmax = -98, ymax = 20),
             crs = "EPSG:4326", names = "elev")

cog_file <- tempfile(fileext = ".tif")
tr_write(r, cog_file, cog = TRUE, overviews = c(2L, 4L))

r_cog <- tr_raster(cog_file)
win   <- tr_read_window(r_cog, col = 17, row = 17, width = 32, height = 32)
r_utm <- tr_warp(r_cog, "EPSG:32614", resampling = "bilinear")
slope <- tr_dem(r_utm, "slope")

zone <- tr_vector("POLYGON ((-99.5 18.5, -98.5 18.5, -98.5 19.5, -99.5 19.5, -99.5 18.5))",
                crs = "EPSG:4326")
tr_zonal_stats(zone, r_cog, stats = c("mean", "stddev", "min", "max", "quantile_50"), fractional = TRUE)
```

## License

The R binding source files in `r/` are licensed under `MIT`. The bundled `terrio` engine combines `MIT`, `MPL-2.0`, and `Apache-2.0` components (`MIT AND MPL-2.0 AND Apache-2.0`), and `DESCRIPTION` declares `License: MIT + file LICENSE`, with the bundled `MPL-2.0` and `Apache-2.0` components listed in `inst/COPYRIGHTS`.
