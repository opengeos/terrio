# terrio for R

Zero-system-dependency geospatial raster, vector, tile archive, and multidimensional Zarr I/O and spatial operations for **R** and **WebR**, powered by pure-Rust [`terrio`](https://terrio.dev) and [`savvy`](https://github.com/yutannihilation/savvy).

## Highlights

- **Zero C/C++ System Libraries:** Compiles and runs without `libgdal`, `libproj`, `libgeos`, `libhdf5`, or `libsqlite3` on Linux, macOS, Windows, HPC clusters (Slurm/Apptainer), minimal containers, and WebAssembly (`wasm32-unknown-emscripten`).
- **Cloud- & Web-Native Formats:**
  - **Cloud Optimized GeoTIFF (`COG`):** Lazy windowed reads (`tr_window()`), automatic overview pyramid previews (`tr_preview()`), COG creation (`tr_write(..., cog = TRUE)`), and validation (`tr_validate_cog()`).
  - **Zero-TLS HTTP Range Streaming:** Caller-driven `SparseFile` byte-range state machine streams remote `https://` COGs, Hilbert-indexed `FlatGeobuf` (`.fgb`), and `PMTiles` v3 archives using R's native OS-certificate-backed `curl` handle — zero TLS or SIMD assembly crates in Rust.
  - **Pure-Rust `Zarr` v2/v3 & `GeoZarr`:** Read and write georeferenced 2D/3D rasters and lazy N-D hyperslab cubes (`tr_cube()`, `tr_slice()`, `tr_isel()`).
  - **Vector, GeoParquet & Tile Formats:** `FlatGeobuf`, `GeoPackage`, `GeoJSON`, `TopoJSON`, `Shapefile`, `KML`/`KMZ`, `GML`, `GPX`, `CSV`, `PMTiles` v3, `MBTiles`, in-memory `raw` byte buffers (`tr_open_bytes()`, `tr_write_bytes()`), and zero-Rust-crate **GeoParquet v1.1** (`tr_vect("*.parquet")`, `tr_write(v, "*.parquet")` with `covering.bbox` row-group predicate pushdown via optional `arrow`).
- **GDAL 3.13 Conformance Operations:** Pure-Rust reprojection across 6,458 EPSG codes (`tr_warp()`, `tr_project()`, `tr_project_xy()`), extent/cutline cropping & polygon masking (`tr_crop(..., mask = TRUE)`), rasterization (`tr_rasterize()`), CRS-aware tiled point interpolation (`tr_sample()`), exact fractional-coverage zonal statistics (`tr_zonal(..., weights = "area")`), contours & isobands (`tr_contour()`), and DEM terrain derivatives (`tr_dem()`).
- **Bidirectional Apache Arrow & Cloud/Web Ecosystem Bridges:**
  - **Zero-Crate Arrow C Data Stream:** Chunked `ArrowArrayStream` producer and consumer (`tr_arrow_stream()`, `tr_from_arrow()`) with `geoarrow.wkb` PROJJSON metadata, `geoarrow.wkt` & `geoarrow.point` (`struct` and `fixed_size_list`) ingestion, dictionary columns, antimeridian-aware bbox filtering, and delayed S3 integration for `nanoarrow` (`as_nanoarrow_array_stream`) and `arrow` (`as_record_batch_reader`, `as_arrow_table`).
  - **Cloud `arrow::FileSystem` & Web/MapLibre Streaming:** Stream `COG`, `FlatGeobuf`, `PMTiles`, and `Zarr` directly from authenticated `arrow::s3_bucket()` / `arrow::gs_bucket()` (`tr_arrow_fetcher()`), encode RFC 2397 `data:` URIs (`tr_data_uri()`), or serve in-memory `PMTiles`/`COG` assets over RFC 9110 HTTP `206 Partial Content` + CORS (`tr_range_handler()`).
  - **Spatial R & C-ABI Bridges:** `wk::as_wkb()`, `as_terra()`, `as_sf()`, `as_terrio()`, and a stable cross-package C callable vtable (`inst/include/terrio_abi.h`, `LinkingTo: terrio`).

## Installation

Requires Rust (`rustc >= 1.90.0` and `cargo`) and R (`>= 4.2.0`):

```sh
R CMD INSTALL r
```

Or from GitHub with `remotes`:

```r
remotes::install_github("opengeos/terrio", subdir = "r")
```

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

## Cross-Package C-ABI (`LinkingTo: terrio`)

Downstream R packages can include `LinkingTo: terrio` in `DESCRIPTION` and `#include <terrio_abi.h>` to call `terrio_abi_v1()` (`stack_open`, `stack_read_strip_f32`, `stack_write_geotiff_f32`, `transform_xy`) via `R_GetCCallable("terrio", "terrio_abi_v1")` without re-vendoring `terrio`.

## License

MIT. See `LICENSE` and `inst/AUTHORS`.
