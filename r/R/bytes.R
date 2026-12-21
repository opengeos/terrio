# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

#' Open a Raster or Vector Dataset from Raw Bytes (`terrio::memory::open_bytes`)
#'
#' Decodes an in-memory `raw` byte vector into a `terrio_rast` or `terrio_vect`,
#' inferring the format from `filename` and the file header. On native builds,
#' eager decoding may stage bytes in a per-call temporary directory for
#' file-based drivers (removed on return). When `lazy = TRUE`, window-capable
#' raster formats (such as `GeoTIFF` / `COG`) open lazily and decode windows on
#' demand.
#'
#' @param data A `raw` byte vector containing an encoded raster or vector file
#'   (including multi-file zip archives such as zipped Shapefiles).
#' @param filename Virtual filename hint used for format detection (e.g.
#'   `"raster.tif"`, `"layer.fgb"`, `"layer.gpkg"`, `"layer.shp.zip"`).
#' @param lazy Logical; when `TRUE`, open the raster lazily for windowed reads
#'   instead of decoding pixels immediately (default `FALSE`, matching Python's
#'   `terrio.open_bytes()`). `lazy = TRUE` is an error for vector data: it
#'   applies only to rasters.
#' @return A `terrio_rast` or `terrio_vect`.
#' @export
#' @examples
#' r <- tr_raster(matrix(1:12, 3, 4, byrow = TRUE),
#'                ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 3), crs = "EPSG:4326")
#' raw_tif <- tr_to_bytes(r, "sample.tif")
#' r_back <- tr_open_bytes(raw_tif, "sample.tif", lazy = TRUE)
#' dim(r_back)
tr_open_bytes <- function(data, filename, lazy = FALSE) {
  if (!is.raw(data)) {
    stop("`data` must be a `raw` byte vector.", call. = FALSE)
  }
  if (!is.character(filename) || length(filename) != 1L || is.na(filename) || !nzchar(trimws(filename))) {
    stop("`filename` must be a single non-empty character string.", call. = FALSE)
  }
  if (!is.logical(lazy) || length(lazy) != 1L || is.na(lazy)) {
    stop("`lazy` must be `TRUE` or `FALSE`.", call. = FALSE)
  }
  res <- tr_open_bytes_impl(data, filename, lazy)
  if (identical(res$kind, "raster")) {
    h <- .savvy_wrap_TrRast(res$handle)
    return(.new_terrio_rast(h, raw = data, raw_name = filename, lazy = lazy))
  }
  h <- .savvy_wrap_TrVect(res$handle)
  .new_terrio_vect(h, raw = data, raw_name = filename, active_layer = h$active_layer_name())
}

#' Serialize a Raster, Vector, or Multidimensional Dataset to Raw Bytes
#'
#' Encodes a `terrio_rast`, `terrio_vect`, or `terrio_mdim` into a `raw` byte
#' vector, matching Python's `Raster.to_bytes()`, `Layer.to_bytes()`, and
#' `MultidimDataset.to_bytes()`. On native builds, most file-based drivers stage
#' output in a per-call temporary directory (removed on return). Multi-file
#' formats (such as Shapefiles) are returned as a zip archive. For
#' `terrio_mdim`, `tr_to_bytes()` produces NetCDF-4 bytes; use
#' [tr_to_zarr_store()] for an in-memory Zarr v2 key/value list.
#'
#' @param x A `terrio_rast`, `terrio_vect`, or `terrio_mdim`.
#' @param filename Virtual filename hint used to select the output format when
#'   `driver = NULL` (defaults to `"raster.tif"` for rasters and
#'   `"layer.geojson"` for vectors).
#' @param driver Optional explicit driver name (e.g. `"GTiff"`, `"COG"`,
#'   `"FlatGeobuf"`, `"GPKG"`, `"GeoJSON"`, `"Shapefile"`).
#' @param compress Optional compression codec for rasters (`"DEFLATE"`,
#'   `"ZSTD"`, `"LZW"`, `"NONE"`, `"WEBP"`, `"JPEG"`). Defaults to `"DEFLATE"`
#'   when `cog = TRUE`.
#' @param cog Logical; write a Cloud Optimized GeoTIFF when `TRUE` (rasters
#'   only).
#' @param tile_size Optional internal TIFF/COG tile dimension (rasters only).
#' @param overviews Optional integer vector of overview decimation factors
#'   (e.g. `c(2L, 4L)`, rasters only).
#' @param creation_options Optional named character vector of driver creation
#'   options (or `"KEY=VALUE"` strings).
#' @param all_layers Logical; when `TRUE` and `x` is a multi-layer
#'   `terrio_vect`, write all layers in the dataset rather than only the active
#'   layer (vectors only).
#' @return A `raw` byte vector.
#' @export
#' @examples
#' v <- tr_vector(data.frame(x = c(-99, -98), y = c(19, 20), id = 1:2), crs = "EPSG:4326")
#' buf <- tr_to_bytes(v, "points.fgb")
#' length(buf)
tr_to_bytes <- function(
    x,
    filename = NULL,
    driver = NULL,
    compress = NULL,
    cog = FALSE,
    tile_size = NULL,
    overviews = integer(),
    creation_options = character(),
    all_layers = FALSE) {
  if (inherits(x, "terrio_rast")) {
    fname <- if (is.null(filename)) "raster.tif" else as.character(filename)[1L]
    if (is.na(fname) || !nzchar(trimws(fname))) {
      stop("`filename` must be a single non-empty character string.", call. = FALSE)
    }
    drv <- if (is.null(driver)) "" else as.character(driver)[1L]
    if (isTRUE(cog) && nzchar(drv) && !identical(toupper(drv), "COG")) {
      stop(sprintf("`cog = TRUE` writes a COG; it conflicts with `driver = \"%s\"`.", drv), call. = FALSE)
    }
    co <- .split_creation_options(creation_options)
    comp <- if (!is.null(compress)) as.character(compress)[1L] else if (isTRUE(cog)) "DEFLATE" else ""
    ts <- if (is.null(tile_size)) {
      0L
    } else {
      if (!is.numeric(tile_size) || length(tile_size) != 1L || !is.finite(tile_size) ||
          tile_size < 1 || tile_size != floor(tile_size)) {
        stop("`tile_size` must be a single positive integer.", call. = FALSE)
      }
      as.integer(tile_size)
    }
    return(.with_rast_io(x, function(h) {
      h$to_bytes(fname, drv, comp, isTRUE(cog), ts, as.integer(overviews), co$keys, co$vals)
    }))
  }
  if (inherits(x, "terrio_vect")) {
    fname <- if (is.null(filename)) "layer.geojson" else as.character(filename)[1L]
    if (is.na(fname) || !nzchar(trimws(fname))) {
      stop("`filename` must be a single non-empty character string.", call. = FALSE)
    }
    drv <- if (is.null(driver)) "" else as.character(driver)[1L]
    co <- .split_creation_options(creation_options)
    return(.vect_handle(x)$to_bytes(fname, drv, co$keys, co$vals, isTRUE(all_layers)))
  }
  if (inherits(x, "terrio_mdim")) {
    if (!is.null(compress) || isTRUE(cog) || !is.null(tile_size) || length(overviews) ||
        length(creation_options) || isTRUE(all_layers)) {
      stop(
        "`compress`, `cog`, `tile_size`, `overviews`, `creation_options`, and `all_layers` ",
        "are not supported for `terrio_mdim` in `tr_to_bytes()`.",
        call. = FALSE
      )
    }
    if (!is.null(driver)) {
      drv <- trimws(as.character(driver)[1L])
      if (is.na(drv) || !tolower(drv) %in% c("netcdf", "nc")) {
        stop("`tr_to_bytes()` for `terrio_mdim` writes NetCDF-4 bytes; use `tr_to_zarr_store()` for Zarr.", call. = FALSE)
      }
    }
    if (!is.null(filename)) {
      fname <- trimws(as.character(filename)[1L])
      if (is.na(fname) || !nzchar(fname)) {
        stop("`filename` must be a single non-empty character string.", call. = FALSE)
      }
      ext <- tolower(tools::file_ext(fname))
      if (!ext %in% c("nc", "nc4", "cdf")) {
        stop("`tr_to_bytes()` for `terrio_mdim` requires a `.nc`/`.nc4`/`.cdf` filename; use `tr_to_zarr_store()` for Zarr.", call. = FALSE)
      }
    }
    return(.mdim_handle(x)$to_bytes())
  }
  stop(sprintf("`tr_to_bytes()` is not defined for class '%s'.", class(x)[1L]), call. = FALSE)
}

#' Validate a Cloud Optimized GeoTIFF (`terrio::validate_cog`)
#'
#' Checks whether a GeoTIFF file or raw byte buffer conforms to Cloud Optimized
#' GeoTIFF (COG) layout rules under the `"rio-cogeo"` (default) or `"gdal"`
#' validation profile without decoding full pixel arrays.
#'
#' @param x A local file path or a `raw` byte vector (URLs require a build with
#'   the Rust `remote` feature enabled, which is off in the default R package).
#'   Passing a `terrio_rast` is an error, matching Python's
#'   `terrio.validate_cog()`.
#' @param strict Logical; treat missing-overview warnings as errors
#'   (`FALSE` default).
#' @param profile Validation profile: `"rio-cogeo"` (default) or `"gdal"`.
#' @param full_check Optional logical for the `"gdal"` profile controlling
#'   whether every block's structural promises are inspected (`NULL` uses core's
#'   default: `TRUE` for local files and raw bytes).
#' @return A named list with elements `is_valid` (logical scalar), `errors`
#'   (character vector), and `warnings` (character vector).
#' @export
#' @examples
#' r <- tr_raster(matrix(seq_len(64), 8, 8),
#'                ext = c(xmin = 0, ymin = 0, xmax = 8, ymax = 8), crs = "EPSG:4326")
#' cog_bytes <- tr_to_bytes(r, "demo.tif", cog = TRUE, overviews = c(2L, 4L))
#' tr_validate_cog(cog_bytes)
tr_validate_cog <- function(x, strict = FALSE, profile = c("rio-cogeo", "gdal"), full_check = NULL) {
  if (inherits(x, "terrio_rast")) {
    stop("`tr_validate_cog()` takes a file path or raw bytes, not a `terrio_rast`.", call. = FALSE)
  }
  if (!is.logical(strict) || length(strict) != 1L || is.na(strict)) {
    stop("`strict` must be `TRUE` or `FALSE`.", call. = FALSE)
  }
  profile <- match.arg(profile)
  has_fc <- !is.null(full_check)
  fc_val <- FALSE
  if (has_fc) {
    if (!is.logical(full_check) || length(full_check) != 1L || is.na(full_check)) {
      stop("`full_check` must be `NULL`, `TRUE`, or `FALSE`.", call. = FALSE)
    }
    fc_val <- isTRUE(full_check)
  }
  if (is.raw(x)) {
    return(tr_validate_cog_bytes_impl(x, strict, profile, has_fc, fc_val))
  }
  if (is.character(x) && length(x) == 1L && !is.na(x) && nzchar(trimws(x))) {
    src <- if (file.exists(x)) normalizePath(x, mustWork = TRUE) else x
    return(tr_validate_cog_path_impl(src, strict, profile, has_fc, fc_val))
  }
  stop("`tr_validate_cog()` requires a file path or a `raw` byte vector.", call. = FALSE)
}
