# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

#' Convert Between 'terrio' and 'terra' / 'sf' Objects
#'
#' `as_terra()` is an S3 generic converting a `terrio_rast` into a
#' `terra::SpatRaster` (using zero-copy file handoff when disk-backed, while
#' preserving in-session CRS and band-name overrides; cells invalid in the
#' dataset mask, which 'terra' does not read, become `NA`, through a temporary
#' file that holds the mask) and a `terrio_vect` into a
#' `terra::SpatVector`. `as_sf()` is an S3 generic converting a `terrio_vect`
#' into an `sf::sf` data frame via WKB. `as_terrio()` converts `SpatRaster`,
#' `SpatVector`, `sf`, `sfc`, 'wk' vectors (`wk::wkb()`, `wk::wkt()`,
#' `wk::xy()`, ...), `nanoarrow_array_stream`, matrices, arrays, or file paths into
#' `terrio_rast` / `terrio_vect`.
#'
#' When 'wk' is installed, a `terrio_vect` is also a 'wk' handleable:
#' `wk::as_wkb()`, `wk::wk_crs()` and every function built on `wk::wk_handle()`
#' accept it. A feature without a geometry becomes a missing ('NULL') 'wk'
#' geometry, and back.
#'
#' When 'nanoarrow' is installed, `terrio_vect` also implements
#' `nanoarrow::as_nanoarrow_array_stream()` and
#' `nanoarrow::infer_nanoarrow_schema()`.
#'
#' @param x Object to convert.
#' @param ... Additional arguments passed to methods.
#' @return
#' - `as_terra()`: A `terra::SpatRaster` or `terra::SpatVector`.
#' - `as_sf()`: An `sf::sf` object.
#' - `as_terrio()`: A `terrio_rast` or `terrio_vect`.
#' @export
#' @examples
#' r <- tr_raster(matrix(1:12, 3, 4, byrow = TRUE),
#'              ext = c(xmin = -100, ymin = 18, xmax = -96, ymax = 21), crs = "EPSG:4326")
#' if (requireNamespace("terra", quietly = TRUE)) {
#'   sr <- as_terra(r)
#'   r_back <- as_terrio(sr)
#'   dim(r_back)
#' }
as_terra <- function(x, ...) {
  UseMethod("as_terra")
}

# terra reads no per-dataset mask (an internal TIFF mask, a `.msk` sidecar): the cells the mask of
# `x` marks invalid become `NA` in `sr`, the same file read by terra. The mask goes through a file
# on the grid of `x`, so that it is not held in R, and terra orders the rows of a south-up raster
# as it orders those of `sr`. `sr` itself, still read from its file, is returned when no cell is
# invalid.
.mask_terra <- function(x, sr) {
  path <- tempfile(fileext = ".tif")
  on.exit(unlink(path))
  if (!isTRUE(.rast_handle(x)$write_mask(path))) {
    return(sr)
  }
  mask <- terra::rast(path)
  terra::ext(mask) <- terra::ext(sr)
  terra::crs(mask) <- terra::crs(sr)
  terra::mask(sr, mask, maskvalues = 0)
}

#' @export
as_terra.terrio_rast <- function(x, ...) {
  if (!requireNamespace("terra", quietly = TRUE)) {
    stop("Package 'terra' is required for `as_terra()`.", call. = FALSE)
  }
  # terra grids are axis-aligned and north-up: refuse a rotated or sheared grid rather than
  # move its pixels. A south-up grid (positive pixel height) keeps its rows south first, so
  # only terra reading the file itself places them correctly.
  info <- .rast_handle(x)$info_json(FALSE)
  gt_txt <- regmatches(info, regexec('"geo_transform":\\[([^]]*)\\]', info))[[1L]]
  south_up <- FALSE
  if (length(gt_txt) == 2L) {
    gt <- as.numeric(strsplit(gt_txt[2L], ",", fixed = TRUE)[[1L]])
    if (length(gt) == 6L && (gt[3L] != 0 || gt[5L] != 0)) {
      stop("`as_terra()` cannot convert a rotated or sheared raster: terra grids are axis-aligned. Warp it first with `tr_warp()`.", call. = FALSE)
    }
    south_up <- length(gt) == 6L && gt[6L] > 0
  }
  # Fast zero-copy file handoff when lazily backed by a local raster file that is still the
  # one the handle opened (a replaced file would give terra other values than the handle).
  rast_path <- .env_field(x, "path")
  rast_stamp <- .env_field(x, "file_stamp")
  if (isTRUE(.rast_handle(x)$is_lazy()) && !is.null(rast_path) && is.null(.env_field(x, "raw")) &&
      !is.null(rast_stamp) && identical(rast_stamp, .file_stamp(rast_path))) {
    sr_try <- tryCatch(terra::rast(rast_path), error = function(e) NULL)
    if (!is.null(sr_try)) {
      sr_try <- .mask_terra(x, sr_try)
      if (!is.null(.env_field(x, "crs_override"))) {
        terra::crs(sr_try) <- tr_crs(x)$wkt
      }
      # The same band names whichever path converts the raster.
      names(sr_try) <- names(x)
      return(sr_try)
    }
  }
  if (south_up) {
    stop("`as_terra()` cannot convert a south-up raster held in memory: terra grids are north-up. Warp it first with `tr_warp()`.", call. = FALSE)
  }
  d <- dim(x)
  ext <- .ext_internal(x)
  crs_wkt <- tr_crs(x)$wkt
  sr <- terra::rast(
    nrows = d[1L],
    ncols = d[2L],
    nlyrs = d[3L],
    xmin = ext[1L],
    xmax = ext[2L],
    ymin = ext[3L],
    ymax = ext[4L],
    crs = crs_wkt
  )
  terra::values(sr) <- .read_cells(x)
  names(sr) <- names(x)
  sr
}

#' @export
as_terra.terrio_vect <- function(x, ...) {
  if (!requireNamespace("terra", quietly = TRUE)) {
    stop("Package 'terra' is required for `as_terra()`.", call. = FALSE)
  }
  wkt <- .vect_handle(x)$wkt_vec()
  if (anyNA(wkt)) {
    stop(
      sprintf(
        "`as_terra()` cannot convert features without a geometry (%d of %d); drop them first, e.g. `x[!is.na(as.data.frame(x, geometry = \"wkt\")$geometry), ]`.",
        sum(is.na(wkt)), length(wkt)
      ),
      call. = FALSE
    )
  }
  attrs <- as.data.frame(x, geometry = "none")
  crs_wkt <- tr_crs(x)$wkt
  sv <- terra::vect(wkt, crs = crs_wkt)
  if (ncol(attrs) > 0L) {
    terra::values(sv) <- attrs
  }
  sv
}

#' @export
as_terra.default <- function(x, ...) {
  stop(sprintf("`as_terra()` is not defined for class '%s'.", class(x)[1L]), call. = FALSE)
}

#' @rdname as_terra
#' @export
as_sf <- function(x, ...) {
  UseMethod("as_sf")
}

#' @export
as_sf.terrio_vect <- function(x, ...) {
  if (!requireNamespace("sf", quietly = TRUE)) {
    stop("Package 'sf' is required for `as_sf()`.", call. = FALSE)
  }
  wkb <- .vect_handle(x)$wkb_list()
  # sf has no missing geometry and reads a null one from a file as empty, so a
  # feature without a geometry becomes GEOMETRYCOLLECTION EMPTY.
  missing_geom <- lengths(wkb) == 0L
  if (any(missing_geom)) {
    wkb[missing_geom] <- list(as.raw(c(1L, 7L, 0L, 0L, 0L, 0L, 0L, 0L, 0L)))
  }
  wkb <- structure(wkb, class = "WKB")
  crs_info <- tr_crs(x)
  crs_arg <- if (!isTRUE(crs_info$is_empty) && nzchar(crs_info$wkt)) {
    sf::st_crs(crs_info$wkt)
  } else {
    sf::NA_crs_
  }
  sfc <- sf::st_as_sfc(wkb, crs = crs_arg)
  attrs <- as.data.frame(x, geometry = "none")
  sf::st_sf(attrs, geometry = sfc)
}

#' @export
as_sf.default <- function(x, ...) {
  stop(sprintf("`as_sf()` is not defined for class '%s'.", class(x)[1L]), call. = FALSE)
}

#' @rdname as_terra
#' @export
as_terrio <- function(x, ...) {
  UseMethod("as_terrio")
}

#' @export
as_terrio.terrio_rast <- function(x, ...) x

#' @export
as_terrio.terrio_vect <- function(x, ...) x

#' @export
as_terrio.SpatRaster <- function(x, ...) {
  if (!requireNamespace("terra", quietly = TRUE)) {
    stop("Package 'terra' is required.", call. = FALSE)
  }
  # A session NAflag or scale/offset override changes the values terra reads, so only an
  # unmodified file-backed raster is reopened from its file.
  so <- terra::scoff(x)
  plain_scoff <- all(so[, 1L] == 1) && all(so[, 2L] == 0)
  if (!any(terra::inMemory(x)) && !any(terra::window(x)) && all(is.na(terra::NAflag(x))) && plain_scoff) {
    src_df <- terra::sources(x, bands = TRUE)
    unique_files <- unique(src_df$source)
    if (length(unique_files) == 1L && nzchar(unique_files[1L]) && file.exists(unique_files[1L])) {
      r_full <- tryCatch(tr_raster(unique_files[1L], ...), error = function(e) NULL)
      if (!is.null(r_full) &&
          identical(as.integer(src_df$bands), seq_len(dim(r_full)[3L])) &&
          identical(as.integer(c(terra::nrow(x), terra::ncol(x))), as.integer(dim(r_full)[1:2])) &&
          isTRUE(all.equal(.ext_internal(r_full), as.double(as.vector(terra::ext(x))), tolerance = 1e-9))) {
        in_crs <- terra::crs(x)
        if (is.na(in_crs)) in_crs <- ""
        file_crs <- tr_crs(r_full)
        same_crs <- if (!nzchar(trimws(in_crs))) {
          isTRUE(file_crs$is_empty)
        } else {
          in_parsed <- tryCatch(tr_parse_crs_impl(in_crs), error = function(e) NULL)
          !is.null(in_parsed) && (
            (!is.na(in_parsed$epsg) && !is.na(file_crs$epsg) && identical(in_parsed$epsg, file_crs$epsg)) ||
              (nzchar(in_parsed$proj4) && identical(in_parsed$proj4, file_crs$proj4)) ||
              identical(in_parsed$wkt, file_crs$wkt)
          )
        }
        if (!same_crs) {
          r_full <- tr_assign_crs(r_full, in_crs)
        }
        if (!identical(as.character(names(x)), names(r_full))) {
          names(r_full) <- as.character(names(x))
        }
        return(r_full)
      }
    }
  }
  nr <- terra::nrow(x)
  nc <- terra::ncol(x)
  nb <- terra::nlyr(x)
  ex <- as.vector(terra::ext(x)) # xmin, xmax, ymin, ymax
  crs_wkt <- terra::crs(x)
  if (is.na(crs_wkt)) crs_wkt <- ""
  mat <- terra::values(x, mat = TRUE)
  dx <- (ex[2L] - ex[1L]) / nc
  dy <- (ex[4L] - ex[3L]) / nr
  gt <- c(ex[1L], dx, 0.0, ex[4L], 0.0, -dy)
  h <- TrRast$from_values(
    as.double(mat),
    as.integer(nr),
    as.integer(nc),
    as.integer(nb),
    as.double(gt),
    as.character(crs_wkt)[1L],
    FALSE,
    0.0,
    as.character(names(x)),
    "float64"
  )
  .new_terrio_rast(h)
}

.decode_hex_wkb <- function(hex_vec) {
  lapply(hex_vec, function(s) {
    if (is.na(s) || !nzchar(s)) return(raw(0))
    if (nchar(s) %% 2L != 0L) {
      stop("Invalid hex WKB geometry from terra::geom(hex = TRUE).", call. = FALSE)
    }
    n <- nchar(s) %/% 2L
    idx <- seq.int(1L, by = 2L, length.out = n)
    bytes <- strtoi(substring(s, idx, idx + 1L), base = 16L)
    if (anyNA(bytes)) {
      stop("Invalid hex WKB geometry from terra::geom(hex = TRUE).", call. = FALSE)
    }
    as.raw(bytes)
  })
}

#' @export
as_terrio.SpatVector <- function(x, ...) {
  if (!requireNamespace("terra", quietly = TRUE)) {
    stop("Package 'terra' is required.", call. = FALSE)
  }
  wkb_list <- if (utils::packageVersion("terra") >= "1.7.71") {
    terra::geom(x, wkb = TRUE)
  } else {
    .decode_hex_wkb(terra::geom(x, hex = TRUE))
  }
  attrs <- as.data.frame(x)
  crs_wkt <- terra::crs(x)
  .vect_from_wkb_and_df(wkb_list, attrs, crs = crs_wkt, layer_name = "spatvector")
}

#' @export
as_terrio.sf <- function(x, ...) {
  if (!requireNamespace("sf", quietly = TRUE)) {
    stop("Package 'sf' is required.", call. = FALSE)
  }
  geom_col <- attr(x, "sf_column")
  sfc <- sf::st_geometry(x)
  wkb_list <- unclass(sf::st_as_binary(sfc, EWKB = FALSE))
  wkt_raw <- sf::st_crs(sfc)$wkt
  crs_wkt <- if (is.null(wkt_raw) || is.na(wkt_raw)) "" else wkt_raw
  attrs <- sf::st_drop_geometry(x)
  .vect_from_wkb_and_df(wkb_list, attrs, crs = crs_wkt, layer_name = geom_col %||% "sf")
}

#' @export
as_terrio.sfc <- function(x, ...) {
  if (!requireNamespace("sf", quietly = TRUE)) {
    stop("Package 'sf' is required.", call. = FALSE)
  }
  wkb_list <- unclass(sf::st_as_binary(x, EWKB = FALSE))
  wkt_raw <- sf::st_crs(x)$wkt
  crs_wkt <- if (is.null(wkt_raw) || is.na(wkt_raw)) "" else wkt_raw
  .vect_from_wkb_and_df(wkb_list, data.frame(row.names = seq_along(wkb_list)), crs = crs_wkt, layer_name = "sfc")
}


#' @export
as_terrio.matrix <- function(x, ...) {
  tr_raster(x, ...)
}

#' @export
as_terrio.array <- function(x, ...) {
  tr_raster(x, ...)
}

#' @export
as_terrio.character <- function(x, ...) {
  p <- x[1L]
  if (file.exists(p)) {
    inf <- tryCatch(tr_info(p), error = function(e) NULL)
    # Without jsonlite, tr_info() returns the JSON text unparsed.
    if (!is.null(inf) && (!is.null(inf$layers) || isTRUE(grepl('"layers"\\s*:', inf$json)))) {
      return(tr_vector(p, ...))
    }
  }
  tr_raster(p, ...)
}
