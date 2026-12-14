# terrio for R

Zero-system-dependency geospatial raster, vector, tile archive, and multidimensional Zarr I/O and spatial operations for **R**, powered by pure-Rust [`terrio`](https://terrio.dev) and [`savvy`](https://github.com/yutannihilation/savvy).

## Highlights

- **Zero C/C++ System Libraries:** Compiles and runs without `libgdal`, `libproj`, `libgeos`, `libhdf5`, or `libsqlite3` on Linux, macOS, Windows, HPC clusters (Slurm/Apptainer), and minimal containers.
- **Cloud- & Web-Native Formats:**
  - **Cloud Optimized GeoTIFF (`COG`):** Lazy windowed reads (`tr_window()`), automatic overview pyramid previews (`tr_preview()`), COG creation (`tr_write(..., cog = TRUE)`), and validation (`tr_validate_cog()`).
  - **Zero-TLS HTTP Range Streaming:** Caller-driven `SparseFile` and `SparseObjects` byte-range state machines stream remote `https://` COGs, Hilbert-indexed `FlatGeobuf` (`.fgb`), `Zarr` v2/v3 stores, and `PMTiles` v3 archives using R's OS-certificate-backed `curl` handle (with HTTP/HTTPS-only redirect guards and cross-origin credential stripping) or custom R callbacks.
  - **Pure-Rust `Zarr` v2/v3 & `GeoZarr`:** Read and write georeferenced 2D/3D rasters and lazy N-D hyperslab cubes (`tr_cube()`, `tr_slice()`, `tr_isel()`).
  - **Vector & Tile Formats:** `FlatGeobuf`, `GeoPackage`, `GeoJSON`, `TopoJSON`, `Shapefile`, `KML`/`KMZ`, `GML`, `GPX`, `CSV`, `PMTiles` v3, `MBTiles`, and in-memory `raw` byte buffers (`tr_open_bytes()`, `tr_write_bytes()`).
- **GDAL 3.13 Conformance Operations:** Pure-Rust reprojection (`tr_warp()`, `tr_project()`, `tr_project_xy()`), extent/cutline cropping & polygon masking (`tr_crop(..., mask = TRUE)`), rasterization (`tr_rasterize()`), CRS-aware tiled point interpolation (`tr_sample()`), exact fractional-coverage zonal statistics (`tr_zonal(..., weights = "area")`), contours & isobands (`tr_contour()`), and DEM terrain derivatives (`tr_dem()`).
- **Spatial R Ecosystem Bridges:** Extensible S3 generics `as_terra()`, `as_sf()`, `as_terrio()`, and optional `wk::as_wkb()` / `wk::wk_crs()` methods.

## Installation & Distribution

Building from a full `terrio` repository checkout requires Rust (`rustc >= 1.90.0` and `cargo`, Rust Edition 2024) and R (`>= 4.2.0`):

```sh
R CMD INSTALL r
```

To stage a self-contained offline source tarball (`terrio_<version>.tar.gz`, bundling `crates/terrio`, `crates/terrio-crs`, and vendored Rust dependencies without modifying tracked files):

```sh
Rscript r/tools/vendor.R
```

Prebuilt binary distributions target **R-universe** alongside source installs; CRAN submission is deferred while the vendored pure-Rust codec graph and `rustc >= 1.90` MSRV exceed standard CRAN source-size and builder-toolchain thresholds.

## Quick Start

```r
library(terrio)

# Construct a raster and write a validated Cloud Optimized GeoTIFF
m <- outer(1:64, 1:64, function(i, j) sin(i / 8) * cos(j / 8) * 1000)
r <- tr_rast(m, ext = c(-100, -98, 18, 20), crs = "EPSG:4326", names = "elev")

cog_file <- tempfile(fileext = ".tif")
tr_write(r, cog_file, cog = TRUE, overviews = c(2L, 4L))
tr_validate_cog(cog_file)

# Lazy window streaming, warping, terrain analysis, and fractional zonal stats
r_cog <- tr_rast(cog_file)
win   <- tr_window(r_cog, col_off = 16, row_off = 16, width = 32, height = 32)
r_utm <- tr_warp(r_cog, "EPSG:32614", method = "bilinear")
slope <- tr_dem(r_utm, "slope")

zone  <- tr_vect("POLYGON ((-99.5 18.5, -98.5 18.5, -98.5 19.5, -99.5 19.5, -99.5 18.5))",
                 crs = "EPSG:4326")
tr_zonal(r_cog, zone, stats = c("mean", "sd", "min", "max", "quantile_50"), weights = "area")
```

## License

The R binding source files in `r/` are licensed under `MIT`. The bundled `terrio` engine combines `MIT`, `MPL-2.0`, and `Apache-2.0` components (`MIT AND MPL-2.0 AND Apache-2.0`), so the combined R package declares `License: MPL-2.0` in `DESCRIPTION`. See `inst/COPYRIGHTS` for full component details.
