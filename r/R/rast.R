# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

.new_terrio_rast <- function(
    handle,
    path = NULL,
    raw = NULL,
    raw_name = "packed.tif",
    names_override = NULL,
    crs_override = NULL,
    lazy = TRUE,
    file_stamp = NULL) {
  env <- new.env(parent = emptyenv())
  env$handle <- handle
  env$path <- path
  env$raw <- raw
  env$raw_name <- raw_name
  env$names_override <- names_override
  env$crs_override <- crs_override
  env$lazy <- isTRUE(lazy)
  env$file_stamp <- file_stamp
  class(env) <- "terrio_rast"
  env
}

# The size and modification time of a raster file when its handle opened it, so code that
# reads the file by path can tell whether it is still the file the handle reads.
.file_stamp <- function(path) {
  if (is.null(path) || !nzchar(path) || !file.exists(path) || dir.exists(path)) return(NULL)
  fi <- file.info(path, extra_cols = FALSE)
  list(size = fi$size, mtime = as.numeric(fi$mtime))
}

.rast_handle <- function(x) {
  if (!inherits(x, "terrio_rast")) {
    stop("Expected a `terrio_rast` object.", call. = FALSE)
  }
  handle <- .env_field(x, "handle")
  if (.tr_xptr_dead(handle)) {
    reopen_lazy <- !isFALSE(.env_field(x, "lazy"))
    raw <- .env_field(x, "raw")
    path <- .env_field(x, "path")
    if (!is.null(raw) && is.raw(raw)) {
      raw_name <- .env_field(x, "raw_name")
      rnm <- if (!is.null(raw_name) && nzchar(raw_name)) raw_name else "packed.tif"
      h <- TrRast$open_bytes(raw, rnm, reopen_lazy)
    } else if (!is.null(path) && nzchar(path) && (file.exists(path) || dir.exists(path))) {
      h <- TrRast$open_path(path, reopen_lazy)
      x$file_stamp <- .file_stamp(path)
    } else if (!is.null(path) && nzchar(path)) {
      # Core opens subdataset strings such as ZARR:"store.zarr":/arr, which file.exists() misses.
      h <- tryCatch(TrRast$open_path(path, reopen_lazy), error = function(e) {
        stop(sprintf("Can't reopen this raster's source '%s' after `readRDS()`: %s", .redact_url_query(path), conditionMessage(e)), call. = FALSE)
      })
    } else {
      stop(
        "This raster was built in memory, or derived from another (a crop, warp, window or DEM ",
        "result), and did not survive `saveRDS()`/`readRDS()`. ",
        "Write it with `tr_write()` before saving, and save the file path.",
        call. = FALSE
      )
    }
    crs_override <- .env_field(x, "crs_override")
    if (!is.null(crs_override)) {
      h <- h$with_crs(as.character(crs_override)[1L])
    }
    names_override <- .env_field(x, "names_override")
    if (!is.null(names_override)) {
      h <- h$with_band_names(as.character(names_override))
    }
    x$handle <- h
    handle <- h
  }
  handle
}

.with_rast_io <- function(x, op_fn) {
  op_fn(.rast_handle(x))
}

#' Open or Construct a 'terrio' Raster (`terrio_rast`)
#'
#' Opens a local raster file (`GeoTIFF`, `COG`, `Zarr` v2/v3, `GeoZarr`,
#' `AAIGrid` `.asc`, `ENVI`, `EHdr` `.bil`/`.flt`, `PNG`, `JPEG`, `WebP`,
#' `VRT`, `SRTMHGT`, `PMTiles`, `MBTiles`), decodes an in-memory `raw` byte
#' vector, or constructs an in-memory raster from a
#' `matrix`, 3D `array`, or `terra::SpatRaster`.
#'
#' @param x A file path, remote URL (on native builds with the `remote`
#'   feature enabled), `raw` byte vector, numeric `matrix`, 3D numeric `array`
#'   (`c(nrow, ncol, nlyr)`), or `SpatRaster`.
#' @param ... Additional arguments passed to methods.
#' @param lazy Logical; when `TRUE` (default), opens window-capable formats
#'   lazily without decoding full pixel arrays into memory, and reads other
#'   formats whole. When `FALSE`, the pixels and their mask are read when opening.
#'   An error opening the file is reported, not retried.
#' @param ext Extent when constructing from a `matrix` or `array`: a named numeric
#'   `c(xmin = , ymin = , xmax = , ymax = )` (in any order), `terra::ext()`,
#'   `sf::st_bbox()` or `terrio_bounds`, in `crs`. Unnamed numerics are an error.
#'   Defaults to `c(xmin = 0, ymin = 0, xmax = ncol, ymax = nrow)`.
#' @param crs Coordinate reference system string (`"EPSG:4326"`, WKT, PROJ, or
#'   PROJJSON) when constructing from a `matrix` or `array`. `ext`, `crs`,
#'   `nodata`, `names` and `datatype` are an error for a file, URL or bytes.
#' @param nodata Nodata value of a `matrix` or `array` raster: a single number,
#'   which may be `NaN`. By default (`NULL`, or `NA`), a raster has one only when
#'   cells are missing (`NA` or `NaN`): `NaN` in a float type, the largest value
#'   of an unsigned integer type and the lowest of a signed one (2^53 and -2^53
#'   for 64 bits), or an error if a cell has that value. A value that `datatype`
#'   cannot hold (`-9999` for `"uint8"`) gives a warning and is not used, which is
#'   an error when cells are missing. For `"float32"` the nearest float32 is used,
#'   as that is what the cells hold: `0.1` becomes `0.10000000149011612`.
#' @param names Optional character vector of band names.
#' @param datatype Storage pixel type for matrix/array inputs (default
#'   `"float64"`, or `"float32"`, `"int16"`, `"uint8"`, etc.). Non-integral
#'   numeric values are rounded when converted to an integer `datatype`.
#' @param name Virtual filename hint (e.g. `"memory.tif"`) when `x` is a `raw`
#'   vector.
#' @return An object of class `"terrio_rast"`. `dim()` of it is
#'   `c(rows, cols, bands)`, the shape of the array from [tr_read()];
#'   `print()` and `tr_info()$size` give width x height, as GDAL does.
#'   Single-index `r[i]` (and `r[[i]]` or `r$band`) selects bands as a
#'   `terrio_rast`, not cells; use `r[rows, cols, bands]` or [tr_read()] to
#'   slice rows/columns or extract pixel values.
#'   Saving a URL-backed raster with `saveRDS()` stores the source URL verbatim
#'   (including any query-string credentials) so `readRDS()` can reopen it.
#' @export
#' @examples
#' m <- matrix(seq_len(12), nrow = 3, ncol = 4, byrow = TRUE)
#' r <- tr_raster(m, ext = c(xmin = -100, ymin = 18, xmax = -96, ymax = 21),
#'              crs = "EPSG:4326", names = "elev")
#' r
#' dim(r)
#' tr_bounds(r)
tr_raster <- function(
    x,
    ...,
    lazy = TRUE,
    ext = NULL,
    crs = "",
    nodata = NULL,
    names = NULL,
    datatype = "float64",
    name = "memory.tif") {
  lazy <- .scalar_lgl(lazy, "lazy")
  # `NA` is no value, as `NULL` is; `NaN` is a nodata value.
  if (is.atomic(nodata) && length(nodata) == 1L && .is_na_only(nodata)) nodata <- NULL
  if (!is.null(nodata) && (!is.numeric(nodata) || length(nodata) != 1L)) {
    stop("`nodata` must be a single number, or `NULL` or `NA` for none.", call. = FALSE)
  }
  if (inherits(x, "terrio_rast") || inherits(x, "SpatRaster")) {
    if (!is.null(ext) || (!is.null(crs) && nzchar(crs)) || !is.null(nodata) || !is.null(names) ||
        !identical(datatype, "float64") || !lazy) {
      stop(
        "`ext`, `crs`, `nodata`, `names`, `datatype` and `lazy` apply only when reading or building a raster; ",
        "set the CRS with `tr_assign_crs()` and band names with `names<-`.",
        call. = FALSE
      )
    }
    return(if (inherits(x, "SpatRaster")) as_terrio(x) else x)
  }
  if (is.null(crs)) crs <- ""
  # A file, URL or bytes carry their own; refuse these rather than drop them.
  if ((is.raw(x) || (is.character(x) && is.null(dim(x)))) &&
    (nzchar(crs) || !is.null(ext) || !is.null(nodata) || !is.null(names) || !identical(datatype, "float64"))) {
    stop("`ext`, `crs`, `nodata`, `names` and `datatype` apply only to a matrix or array; set them after opening a file, e.g. with `tr_assign_crs()`.", call. = FALSE)
  }
  if (is.raw(x)) {
    nm <- as.character(name)[1L]
    h <- TrRast$open_bytes(x, nm, lazy)
    return(.new_terrio_rast(h, raw = x, raw_name = nm, lazy = lazy))
  }
  if (is.matrix(x) || is.array(x)) {
    dims <- dim(x)
    if (length(dims) == 2L) {
      nr <- dims[1L]
      nc <- dims[2L]
      nb <- 1L
      vals <- as.double(t(x))
    } else if (length(dims) == 3L) {
      nr <- dims[1L]
      nc <- dims[2L]
      nb <- dims[3L]
      vals <- as.double(aperm(x, c(2L, 1L, 3L)))
    } else {
      stop("Array inputs to `tr_raster()` must be 2D (`matrix`) or 3D (`array`).", call. = FALSE)
    }
    ext_num <- if (is.null(ext)) {
      c(0.0, as.double(nc), 0.0, as.double(nr))
    } else {
      .check_bbox_crs_str(ext, as.character(crs)[1L])
      .ext_terra_order(ext) %||%
        stop("`ext` must be a named numeric vector `c(xmin = , ymin = , xmax = , ymax = )`, `terra::ext()`, or `sf::st_bbox()`.", call. = FALSE)
    }
    dx <- (ext_num[2L] - ext_num[1L]) / nc
    dy <- (ext_num[4L] - ext_num[3L]) / nr
    if (dx <= 0 || dy <= 0) {
      stop("`ext` for a matrix or array raster must have positive width (`xmax > xmin`) and height (`ymax > ymin`).", call. = FALSE)
    }
    gt <- c(ext_num[1L], dx, 0.0, ext_num[4L], 0.0, -dy)
    bnames <- if (is.null(names)) {
      if (!is.null(dimnames(x)) && length(dims) == 3L && !is.null(dimnames(x)[[3L]])) {
        as.character(dimnames(x)[[3L]])
      } else {
        paste0("lyr.", seq_len(nb))
      }
    } else {
      if (length(names) != nb) {
        stop(sprintf("`names` has %d value(s) for %d band(s).", length(names), nb), call. = FALSE)
      }
      as.character(names)
    }
    has_nd <- !is.null(nodata)
    nd_val <- if (has_nd) as.double(nodata) else 0
    h <- TrRast$from_values(
      vals,
      as.integer(nr),
      as.integer(nc),
      as.integer(nb),
      as.double(gt),
      as.character(crs)[1L],
      has_nd,
      nd_val,
      bnames,
      as.character(datatype)[1L]
    )
    return(.new_terrio_rast(h))
  }
  if (is.character(x) && length(x) >= 1L) {
    if (length(x) > 1L) {
      stop("Pass a single file path or URL to `tr_raster()`.", call. = FALSE)
    }
    src <- x[1L]
    # Preserve GDAL-style subdataset syntax such as ZARR:"store.zarr":/arr
    norm_path <- if (file.exists(src)) normalizePath(src, mustWork = TRUE) else src
    h <- TrRast$open_path(norm_path, lazy)
    return(.new_terrio_rast(h, path = norm_path, lazy = lazy, file_stamp = .file_stamp(norm_path)))
  }
  stop(sprintf("Cannot construct `terrio_rast` from object of class '%s'.", class(x)[1L]), call. = FALSE)
}

#' @export
dim.terrio_rast <- function(x) {
  .rast_handle(x)$dims()
}

#' @export
names.terrio_rast <- function(x) {
  .rast_handle(x)$band_names()
}

#' @export
`names<-.terrio_rast` <- function(x, value) {
  nms <- as.character(value)
  h_new <- .rast_handle(x)$with_band_names(nms)
  .new_terrio_rast(
    h_new,
    path = .env_field(x, "path"),
    raw = .env_field(x, "raw"),
    raw_name = .env_field(x, "raw_name") %||% "packed.tif",
    names_override = nms,
    crs_override = .env_field(x, "crs_override"),
    lazy = !isFALSE(.env_field(x, "lazy")),
    file_stamp = .env_field(x, "file_stamp")
  )
}

#' @export
print.terrio_rast <- function(x, ...) {
  cat("<terrio_rast> ", if (.rast_handle(x)$is_lazy()) "lazy" else "in-memory", "\n", sep = "")
  cat(.with_rast_io(x, function(h) h$info_text()))
  invisible(x)
}

#' Read Pixel Values from a `terrio_rast` or `terrio_mdim_array`
#'
#' Reads all pixels of a `terrio_rast` into a 3D R array with dimensions
#' `c(nrow, ncol, nlyr)` (third dimension named by band names), or materializes
#' a lazy `terrio_mdim_array` view into an R array preserving packed source
#' values (`unscale = FALSE`).
#'
#' @param x A `terrio_rast` or `terrio_mdim_array`.
#' @param unscale Logical; apply band scale/offset metadata when `TRUE`
#'   (default for `terrio_rast`). Must be `FALSE` for a `terrio_mdim_array` view,
#'   whose reads preserve raw packed values (or use `as.array()`).
#' @return For `terrio_rast`, a numeric 3D array with nodata mapped to `NA`. Use
#'   `as.data.frame()` for a cell-by-band table instead. For
#'   `terrio_mdim_array`, an R array (or length-1 atomic vector for 0-D scalars).
#' @export
#' @examples
#' r <- tr_raster(matrix(1:6, nrow = 2, ncol = 3, byrow = TRUE))
#' tr_read(r)
tr_read <- function(x, unscale = TRUE) {
  unscale <- .scalar_lgl(unscale, "unscale")
  if (inherits(x, "terrio_mdim_array")) {
    if (unscale) {
      stop(
        "`tr_read()` on `terrio_mdim_array` preserves raw packed values without scaling; ",
        "call `as.array(x)` or `tr_read(x, unscale = FALSE)` (inspect scale/offset in `tr_info(x)$attributes`).",
        call. = FALSE
      )
    }
    return(as.array(x))
  }
  d <- dim(x)
  vals <- .with_rast_io(x, function(h) h$values(unscale))
  arr <- array(vals, dim = c(d[2L], d[1L], d[3L]))
  out <- aperm(arr, c(2L, 1L, 3L))
  dimnames(out) <- list(NULL, NULL, names(x))
  out
}

# Cell-by-band matrix `(nrow * ncol) x nlyr`, row-major by cell.
.read_cells <- function(x, unscale = TRUE) {
  unscale <- .scalar_lgl(unscale, "unscale")
  d <- dim(x)
  ncells <- prod(as.double(d[1:2]))
  if (ncells > .Machine$integer.max) {
    stop("Raster cell count exceeds 32-bit R matrix row limit; read by window with `tr_read_window()`.", call. = FALSE)
  }
  vals <- .with_rast_io(x, function(h) h$values(unscale))
  m <- matrix(vals, nrow = as.integer(ncells), ncol = d[3L])
  colnames(m) <- names(x)
  m
}

#' Convert a `terrio_rast` to a Data Frame
#'
#' Returns one row per cell (row-major) and one column per band, named by `names(x)`.
#'
#' @param x A `terrio_rast`.
#' @param row.names,optional Passed to [base::as.data.frame()].
#' @param unscale Logical; apply band scale/offset metadata when `TRUE` (default).
#' @param ... Unused.
#' @return A `data.frame` with nodata mapped to `NA`.
#' @export
as.data.frame.terrio_rast <- function(x, row.names = NULL, optional = FALSE, unscale = TRUE, ...) {
  optional <- .scalar_lgl(optional, "optional")
  unscale <- .scalar_lgl(unscale, "unscale")
  as.data.frame(.read_cells(x, unscale = unscale), row.names = row.names, optional = optional)
}

#' @export
as.array.terrio_rast <- function(x, ...) {
  tr_read(x)
}

#' @export
as.matrix.terrio_rast <- function(x, ...) {
  d <- dim(x)
  if (d[3L] != 1L) {
    stop(
      "A multiband raster has no single rows x cols matrix; use `tr_read()` or `as.array()` for a rows x cols x bands array.",
      call. = FALSE
    )
  }
  matrix(tr_read(x), nrow = d[1L], ncol = d[2L])
}

#' @export
`$.terrio_rast` <- function(x, name) {
  nm <- as.character(name)[1L]
  if (is.na(match(nm, names(x)))) {
    return(NULL)
  }
  x[nm]
}

#' @export
`[.terrio_rast` <- function(x, i, j, k, ..., drop = FALSE) {
  d <- dim(x)
  n_args <- nargs() - !missing(drop)
  if (!missing(drop)) drop <- .scalar_lgl(drop, "drop")
  # Single-index `r[bands]` selects bands (pipe-friendly)
  if (n_args == 2L && !missing(i)) {
    bands <- .resolve_band_indices(x, i)
    return(tr_read_window(x, 1L, 1L, d[2L], d[1L], bands = bands, unscale = FALSE))
  }
  rows <- if (missing(i)) seq_len(d[1L]) else .validate_pos_indices(i, d[1L], "row")
  cols <- if (missing(j)) seq_len(d[2L]) else .validate_pos_indices(j, d[2L], "column")
  bands <- if (missing(k)) NULL else .resolve_band_indices(x, k)
  if (!length(rows) || !length(cols)) {
    stop("Row and column selections must be non-empty.", call. = FALSE)
  }
  if (any(diff(rows) != 1L) || any(diff(cols) != 1L)) {
    stop("Contiguous window slices are required for `[` on `terrio_rast`; use `tr_read_window()` or `tr_clip()`.", call. = FALSE)
  }
  tr_read_window(
    x,
    col = min(cols),
    row = min(rows),
    width = length(cols),
    height = length(rows),
    bands = bands,
    unscale = FALSE
  )
}

#' @export
`[[.terrio_rast` <- function(x, i, ...) {
  d <- dim(x)
  bands <- .resolve_band_indices(x, i)
  tr_read_window(x, 1L, 1L, d[2L], d[1L], bands = bands, unscale = FALSE)
}

.resolve_band_indices <- function(x, idx) {
  bnames <- names(x)
  out <- if (is.character(idx)) {
    m <- match(idx, bnames)
    if (anyNA(m)) {
      stop(sprintf("Unknown band name(s): %s", paste(idx[is.na(m)], collapse = ", ")), call. = FALSE)
    }
    as.integer(m)
  } else {
    .validate_pos_indices(idx, length(bnames), "band")
  }
  if (!length(out)) {
    stop("Band selection must be non-empty.", call. = FALSE)
  }
  out
}

.validate_pos_indices <- function(idx, max_n, label) {
  if (is.logical(idx)) {
    if (anyNA(idx)) stop(sprintf("`NA` not permitted in %s subscript.", label), call. = FALSE)
    if (length(idx) > max_n) {
      stop(sprintf("Logical %s subscript is longer than the %d %s(s).", label, max_n, label), call. = FALSE)
    }
    return(which(rep_len(idx, max_n)))
  }
  ii <- as.integer(idx)
  if (anyNA(ii) || any(ii < 1L) || any(ii > max_n)) {
    stop(sprintf("Invalid %s index (must be in 1..%d).", label, max_n), call. = FALSE)
  }
  ii
}

#' Spatial Extent, Resolution, CRS, and Metadata Inspection
#'
#' Query bounding extent, pixel resolution
#' (`c(xres, yres)`), coordinate reference system metadata, overview pyramid
#' levels, or structured dataset metadata (`terrio::info`).
#'
#' @param x A `terrio_rast` or `terrio_vect` (`tr_res()` and `tr_overviews()`:
#'   a `terrio_rast`). `tr_info()` also takes a `terrio_mdim`,
#'   `terrio_mdim_array`, file path, or remote URL (on native builds with the
#'   `remote` feature enabled), and `tr_crs()` a CRS string.
#' @param stats Logical; compute band min/max/mean/sd statistics in `tr_info()`.
#' @return
#' - `tr_bounds()`: Named numeric vector `c(xmin, ymin, xmax, ymax)` of class
#'   `"terrio_bounds"`, in GDAL order.
#' - `tr_res()`: Named numeric vector `c(xres, yres)`.
#' - `tr_crs()`: Named list of class `"terrio_crs"` containing `name`, `wkt`,
#'   `proj4`, `projjson`, `epsg`, `esri`, `authority` (`c(name, code)` or `NA`), `is_geographic`,
#'   `axes` (a `data.frame` of `name`, `abbrev`, `direction`, `unit_name` and
#'   `unit_conversion_factor`), and `is_empty`.
#' - `tr_overviews()`: `data.frame` of overview `(width, height)` levels. A raster
#'   read with `lazy = FALSE`, or derived from another, reports none.
#' - `tr_info()`: Parsed metadata list (or raw JSON list if `jsonlite` is not
#'   installed). For a `terrio_mdim_array` view, `dimensions` reflect the current
#'   view selection and axis order while `chunks` and `coordinates` describe the
#'   source array.
#' @export
#' @examples
#' r <- tr_raster(matrix(1:16, 4, 4), ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4),
#'              crs = "EPSG:4326")
#' tr_bounds(r)
#' tr_res(r)
#' tr_crs(r)$epsg
tr_bounds <- function(x) {
  v <- .ext_internal(x)
  vals <- c(xmin = v[1L], ymin = v[3L], xmax = v[2L], ymax = v[4L])
  class(vals) <- c("terrio_bounds", "numeric")
  vals
}

# Internal extent in terra order `c(xmin, xmax, ymin, ymax)`, as the Rust glue expects.
.ext_internal <- function(x, arg_name = NULL) {
  if (inherits(x, "terrio_rast")) {
    .rast_handle(x)$extent()
  } else if (inherits(x, "terrio_vect")) {
    .vect_handle(x)$extent()
  } else {
    .ext_terra_order(x) %||% {
      msg <- if (is.null(arg_name)) {
        sprintf("`tr_bounds()` is not defined for class '%s'.", class(x)[1L])
      } else {
        sprintf(
          "`%s` must be a named numeric vector `c(xmin = , ymin = , xmax = , ymax = )`, `terra::ext()`, `sf::st_bbox()`, `terrio_bounds`, `terrio_rast`, or `terrio_vect`.",
          arg_name
        )
      }
      stop(msg, call. = FALSE)
    }
  }
}

# Whether two `tr_crs()` summaries name the same CRS: both empty, the same EPSG code, or the same
# PROJ string.
.same_crs <- function(a, b) {
  if (isTRUE(a$is_empty) || isTRUE(b$is_empty)) return(isTRUE(a$is_empty) && isTRUE(b$is_empty))
  (!is.na(a$epsg) && !is.na(b$epsg) && identical(a$epsg, b$epsg)) ||
    (isTRUE(nzchar(a$proj4)) && identical(a$proj4, b$proj4))
}

# Stops when `y` is an `sf::st_bbox()` whose CRS differs from raster `x`'s: its numbers would be
# read in the wrong units. Other extents carry no CRS and are taken in `x`'s.
.check_bbox_crs <- function(y, x) {
  if (!inherits(y, "bbox")) return(invisible())
  .check_bbox_crs_str(y, tr_crs(x)$wkt)
}

# Refuses an `sf::st_bbox()` whose CRS differs from `crs` (a CRS string; `""` for none),
# since its numbers would be read in the wrong units.
.check_bbox_crs_str <- function(y, crs) {
  if (!inherits(y, "bbox") || !nzchar(crs) || !requireNamespace("sf", quietly = TRUE)) return(invisible())
  y_crs <- sf::st_crs(y)
  if (is.na(y_crs) || y_crs == sf::st_crs(crs)) return(invisible())
  stop(
    "The bbox's CRS differs from the raster's; transform it first, e.g. with `sf::st_transform()`.",
    call. = FALSE
  )
}

# Normalize an extent-like object to terra order `c(xmin, xmax, ymin, ymax)` for internal
# use, or `NULL` if `x` is not extent-like. `terra::ext()`, `sf::st_bbox()`, `terrio_bounds` and
# named vectors are read by class or name; unnamed numerics are rejected.
.ext_terra_order <- function(x) {
  nms <- names(x)
  v <- if (inherits(x, "SpatExtent")) {
    as.double(as.vector(x))
  } else if (is.numeric(x) && length(x) == 4L && all(c("xmin", "xmax", "ymin", "ymax") %in% nms)) {
    as.double(c(x[["xmin"]], x[["xmax"]], x[["ymin"]], x[["ymax"]]))
  } else if (is.numeric(x) && length(x) == 4L) {
    stop(
      "Numeric extents must be named, e.g. `c(xmin = , ymin = , xmax = , ymax = )`; ",
      "or pass `terra::ext()`, `sf::st_bbox()` or a `terrio_bounds`.",
      call. = FALSE
    )
  } else {
    return(NULL)
  }
  if (anyNA(v) || any(!is.finite(v))) {
    stop("Extent values must be finite numbers.", call. = FALSE)
  }
  if (v[2L] < v[1L] || v[4L] < v[3L]) {
    stop(sprintf(
      "Invalid extent: xmax < xmin or ymax < ymin (xmin = %.8g, xmax = %.8g, ymin = %.8g, ymax = %.8g). Check the names or the source object.",
      v[1L], v[2L], v[3L], v[4L]
    ), call. = FALSE)
  }
  v
}

#' @export
print.terrio_bounds <- function(x, ...) {
  cat(sprintf(
    "terrio_bounds(xmin = %.8g, ymin = %.8g, xmax = %.8g, ymax = %.8g)\n",
    x[1L], x[2L], x[3L], x[4L]
  ))
  invisible(x)
}

#' @rdname tr_bounds
#' @export
tr_res <- function(x) {
  vals <- .rast_handle(x)$res()
  names(vals) <- c("xres", "yres")
  vals
}

#' @rdname tr_bounds
#' @export
tr_crs <- function(x) {
  info <- if (inherits(x, "terrio_rast")) {
    .rast_handle(x)$crs_info()
  } else if (inherits(x, "terrio_vect")) {
    .vect_handle(x)$crs_info()
  } else if (is.character(x) && length(x) == 1L) {
    tr_parse_crs_impl(x)
  } else {
    stop(sprintf("`tr_crs()` is not defined for class '%s'.", class(x)[1L]), call. = FALSE)
  }
  class(info) <- "terrio_crs"
  info
}

# `EPSG:<code>` or `ESRI:<code>` when the CRS has a code, else its name unless that is empty or
# "unknown".
.crs_label <- function(crs, fallback) {
  if (!is.na(crs$epsg)) {
    paste0("EPSG:", crs$epsg)
  } else if (!is.na(crs$esri)) {
    paste0("ESRI:", crs$esri)
  } else if (nzchar(crs$name) && crs$name != "unknown") {
    crs$name
  } else {
    fallback
  }
}

#' @export
print.terrio_crs <- function(x, ...) {
  if (isTRUE(x$is_empty)) {
    cat("<terrio_crs: empty>\n")
  } else {
    cat(sprintf("<terrio_crs: %s>\n", .crs_label(x, "custom CRS")))
  }
  invisible(x)
}

#' @rdname tr_bounds
#' @param crs Replacement CRS string (`"EPSG:XXXX"`, WKT, PROJ, or `""`);
#'   `tr_assign_crs()` returns `x` with that CRS assigned.
#' @export
tr_assign_crs <- function(x, crs) {
  crs_str <- if (is.null(crs) || length(crs) == 0L || (length(crs) == 1L && is.na(crs))) {
    ""
  } else {
    as.character(crs)[1L]
  }
  if (inherits(x, "terrio_rast")) {
    h_new <- .rast_handle(x)$with_crs(crs_str)
    return(.new_terrio_rast(
      h_new,
      path = .env_field(x, "path"),
      raw = .env_field(x, "raw"),
      raw_name = .env_field(x, "raw_name") %||% "packed.tif",
      names_override = .env_field(x, "names_override"),
      crs_override = crs_str,
      lazy = !isFALSE(.env_field(x, "lazy")),
      file_stamp = .env_field(x, "file_stamp")
    ))
  }
  if (inherits(x, "terrio_vect")) {
    return(.vect_with_crs(x, crs_str))
  }
  stop("`tr_assign_crs()` supports `terrio_rast` and `terrio_vect`.", call. = FALSE)
}

#' @rdname tr_bounds
#' @export
tr_overviews <- function(x) {
  ov <- .rast_handle(x)$overviews()
  data.frame(
    level = seq_along(ov$width) - 1L,
    width = ov$width,
    height = ov$height
  )
}

#' @rdname tr_bounds
#' @export
tr_info <- function(x, stats = FALSE) {
  stats <- .scalar_lgl(stats, "stats")
  json <- if (inherits(x, "terrio_rast")) {
    .with_rast_io(x, function(h) h$info_json(stats))
  } else if (inherits(x, "terrio_vect")) {
    .vect_handle(x)$info_json()
  } else if (inherits(x, "terrio_mdim")) {
    .mdim_handle(x)$info_json()
  } else if (inherits(x, "terrio_mdim_array")) {
    .mdim_array_handle(x)$info_json()
  } else if (is.character(x) && length(x) == 1L) {
    p <- if (file.exists(x)) normalizePath(x, mustWork = TRUE) else x
    tr_info_path_impl(p, stats)
  } else {
    stop(sprintf("`tr_info()` is not defined for class '%s'.", class(x)[1L]), call. = FALSE)
  }
  if (requireNamespace("jsonlite", quietly = TRUE)) {
    jsonlite::fromJSON(json, simplifyVector = TRUE)
  } else {
    list(json = json)
  }
}



#' Lazy Window and Overview Pyramid Streaming
#'
#' `tr_read_window()` reads a rectangular pixel window without decoding the full
#' raster.
#'
#' @param x A `terrio_rast`.
#' @param col,row 1-based column and row of the window's top-left pixel.
#' @param width,height Window width (columns) and height (rows) in pixels.
#' @param bands Optional 1-based integer band indices (or band names).
#' @param overview Optional overview level, counted from 0 as in GDAL and
#'   [tr_overviews()] (`NULL` for full resolution).
#' @param unscale Logical; apply band scale/offset metadata when `TRUE`. Bands are
#'   promoted to `float64` when any selected band has a non-identity scale or
#'   offset, when the selected bands have mixed pixel types, or when a lazy
#'   64-bit integer band has a `nodata` value too large to represent exactly as
#'   a double (without an active mask on the requested level); otherwise the
#'   source pixel type is preserved.
#' @return A `terrio_rast` covering the requested window. The pixels that `x`
#'   masks are `NA` in it too.
#' @export
#' @examples
#' r <- tr_raster(matrix(seq_len(100), 10, 10, byrow = TRUE), crs = "EPSG:4326")
#' w <- tr_read_window(r, col = 3, row = 4, width = 4, height = 5)
#' dim(w)
tr_read_window <- function(
    x,
    col,
    row,
    width,
    height,
    bands = NULL,
    overview = NULL,
    unscale = TRUE) {
  unscale <- .scalar_lgl(unscale, "unscale")
  col <- as.integer(col)[1L]
  row <- as.integer(row)[1L]
  if (is.na(col) || is.na(row) || col < 1L || row < 1L) {
    stop("`col` and `row` are 1-based and must be at least 1.", call. = FALSE)
  }
  band_idx <- if (is.null(bands)) integer() else .resolve_band_indices(x, bands)
  ov_int <- if (is.null(overview)) -1L else as.integer(overview)[1L]
  h_sub <- .with_rast_io(x, function(h) {
    h$read_window(
      col - 1L,
      row - 1L,
      as.integer(width)[1L],
      as.integer(height)[1L],
      band_idx,
      ov_int,
      unscale
    )
  })
  .new_terrio_rast(h_sub)
}



#' Write a Raster, Vector, or Multidimensional Dataset
#'
#' `tr_write_raster()` writes a `terrio_rast` and `tr_write_vector()` writes a
#' `terrio_vect`; `tr_write()` calls the one that fits the class of `x`
#' (including `terrio_mdim` NetCDF-4/Zarr snapshots), passing `...` on.
#'
#' @param x A `terrio_rast` (`tr_write_raster()`), a `terrio_vect`
#'   (`tr_write_vector()`), or either plus `terrio_mdim` (`tr_write()`).
#' @param path Output file or directory path. For a `terrio_mdim` dataset, a
#'   `.nc` or `.zarr` suffix selects NetCDF-4 or Zarr v2 output.
#' @param ... Arguments passed to `tr_write_raster()` or `tr_write_vector()`.
#'   For a `terrio_mdim` dataset, only `overwrite` is accepted (raster and vector
#'   options do not apply).
#' @param driver Optional explicit driver name (e.g. `"GTiff"`, `"COG"`,
#'   `"Zarr"`, `"FlatGeobuf"`, `"GPKG"`, `"GeoJSON"`, `"Shapefile"`). Inferred
#'   from `path` extension when `NULL`.
#' @param compress Optional compression codec (e.g.
#'   `"DEFLATE"`, `"ZSTD"`, `"LZW"`, `"NONE"`, `"WEBP"`, `"JPEG"`). When `NULL`
#'   (default), uses the target driver's native default (`"DEFLATE"` when
#'   `cog = TRUE`).
#' @param cog Logical; write a Cloud Optimized GeoTIFF when `TRUE`.
#' @param tile_size Optional internal TIFF/COG tile dimension (e.g. `256L` or
#'   `512L`).
#' @param overviews Optional integer vector of overview decimation factors (e.g.
#'   `c(2L, 4L, 8L)`).
#' @param creation_options Optional named list, named vector (e.g.
#'   `c(FORMAT = "ZARR_V3", GEOREFERENCING_CONVENTION = "SPATIAL_PROJ")`), or
#'   `"KEY=VALUE"` character strings of driver creation options.
#' @param overwrite Logical; replace an existing target. By default an
#'   existing target is an error, as in GDAL. A `terrio_rast` already open on
#'   the replaced file should be reopened to see the new contents (on Unix an
#'   open handle keeps reading the unlinked inode; on Windows or after lazy
#'   reopen it may read the replacement).
#' @param all_layers Logical; when `TRUE` and `x` is a multi-layer
#'   `terrio_vect`, writes every layer in the dataset rather than only the
#'   active layer (for multi-layer drivers such as `GPKG`).
#' @return `path`, invisibly.
#' @export
tr_write <- function(x, path, ...) {
  if (inherits(x, "terrio_rast")) return(tr_write_raster(x, path, ...))
  if (inherits(x, "terrio_vect")) return(tr_write_vector(x, path, ...))
  if (inherits(x, "terrio_mdim")) return(.write_multidim(x, path, ...))
  if (inherits(x, "terrio_mdim_array")) {
    stop("`tr_write()` writes a `terrio_mdim` dataset, not a `terrio_mdim_array` view.", call. = FALSE)
  }
  stop(sprintf("`tr_write()` is not defined for class '%s'.", class(x)[1L]), call. = FALSE)
}

.write_multidim <- function(x, path, overwrite = FALSE) {
  if (!is.character(path) || length(path) != 1L || is.na(path) || !nzchar(trimws(path))) {
    stop("`path` must be a single non-empty file or directory path.", call. = FALSE)
  }
  overwrite <- .scalar_lgl(overwrite, "overwrite")
  .write_staged(x, path, overwrite, function(write_target) .mdim_handle(x)$write_path(write_target))
}

#' @rdname tr_write
#' @export
tr_write_raster <- function(
    x,
    path,
    driver = NULL,
    compress = NULL,
    cog = FALSE,
    tile_size = NULL,
    overviews = integer(),
    creation_options = character(),
    overwrite = FALSE) {
  cog <- .scalar_lgl(cog, "cog")
  overwrite <- .scalar_lgl(overwrite, "overwrite")
  if (!inherits(x, "terrio_rast")) {
    stop("`tr_write_raster()` requires a `terrio_rast`.", call. = FALSE)
  }
  drv <- if (is.null(driver)) "" else as.character(driver)[1L]
  if (cog && nzchar(drv) && !identical(toupper(drv), "COG")) {
    stop(sprintf("`cog = TRUE` writes a COG; it conflicts with `driver = \"%s\"`.", drv), call. = FALSE)
  }
  co <- .split_creation_options(creation_options)
  comp <- if (!is.null(compress)) as.character(compress)[1L] else if (cog) "DEFLATE" else ""
  ts <- if (is.null(tile_size)) {
    0L
  } else {
    if (!is.numeric(tile_size) || length(tile_size) != 1L || !is.finite(tile_size) || tile_size < 1 || tile_size != floor(tile_size)) {
      stop("`tile_size` must be a single positive integer.", call. = FALSE)
    }
    as.integer(tile_size)
  }
  .write_staged(x, path, overwrite, function(write_target) {
    .with_rast_io(x, function(h) {
      h$write_path(write_target, drv, comp, cog, ts, as.integer(overviews), co$keys, co$vals)
    })
  })
}

#' @rdname tr_write
#' @export
tr_write_vector <- function(
    x,
    path,
    driver = NULL,
    creation_options = character(),
    overwrite = FALSE,
    all_layers = FALSE) {
  overwrite <- .scalar_lgl(overwrite, "overwrite")
  all_layers <- .scalar_lgl(all_layers, "all_layers")
  if (!inherits(x, "terrio_vect")) {
    stop("`tr_write_vector()` requires a `terrio_vect`.", call. = FALSE)
  }
  drv <- if (is.null(driver)) "" else as.character(driver)[1L]
  co <- .split_creation_options(creation_options)
  .write_staged(x, path, overwrite, function(write_target) {
    .vect_handle(x)$write_path(write_target, drv, co$keys, co$vals, all_layers)
  })
}

.mdim_path_gens <- new.env(parent = emptyenv())

.mdim_norm_key <- function(path) {
  normalizePath(path, mustWork = FALSE)
}

.mdim_path_gen <- function(path) {
  key <- .mdim_norm_key(path)
  if (exists(key, envir = .mdim_path_gens, inherits = FALSE)) {
    get(key, envir = .mdim_path_gens, inherits = FALSE)
  } else {
    0L
  }
}

.mdim_bump_path_gen <- function(path) {
  key <- .mdim_norm_key(path)
  assign(key, .mdim_path_gen(path) + 1L, envir = .mdim_path_gens)
}

# Runs `write_fn(target)`, staging the output beside `path` when it replaces an existing target,
# and returns `path` invisibly.
.write_staged <- function(x, path, overwrite, write_fn) {
  overwrite <- .scalar_lgl(overwrite, "overwrite")
  path <- path.expand(as.character(path)[1L])
  target_is_dir <- dir.exists(path)
  target_is_file <- !target_is_dir && file.exists(path)
  use_staging <- FALSE

  if (target_is_dir) {
    if (!overwrite) {
      stop(sprintf("Output directory '%s' already exists and `overwrite = FALSE`.", path), call. = FALSE)
    }
    zarr_markers <- file.path(path, c("zarr.json", ".zgroup", ".zarray"))
    if (!any(file.exists(zarr_markers))) {
      stop(
        sprintf("Refusing to delete existing non-Zarr directory '%s'; remove it manually or specify a `.zarr` target.", path),
        call. = FALSE
      )
    }
    # Stage directory overwrites to a sibling temp path so lazy Zarr rasters/cubes read all source chunks intact
    use_staging <- TRUE
  } else if (target_is_file) {
    if (!overwrite) {
      stop(sprintf("Output file '%s' already exists and `overwrite = FALSE`.", path), call. = FALSE)
    }
    # Stage every existing file, the source itself included, so a failed write leaves the
    # original in place.
    use_staging <- TRUE
  }

  # Staged writes go to a fresh sibling directory under the target's own name, so every file a
  # writer produces (a shapefile's .shx, .dbf, .prj and .cpg included) moves into place together.
  parent_dir <- normalizePath(dirname(path), mustWork = FALSE)
  stage_dir <- if (use_staging) tempfile(pattern = paste0(".terrio_stage_", basename(path), "_"), tmpdir = parent_dir) else NULL
  if (use_staging && !dir.create(stage_dir)) {
    stop(sprintf("Failed to create a staging directory next to '%s'.", path), call. = FALSE)
  }
  write_target <- if (use_staging) file.path(stage_dir, basename(path)) else path
  keep_staged <- FALSE
  if (use_staging) {
    on.exit(if (!keep_staged) unlink(stage_dir, recursive = TRUE), add = TRUE)
  }

  # The existing files the new output replaces: the target, the files the writer produced,
  # managed raster sidecars (.aux.xml, .msk, .ovr), and for a shapefile its other sidecars,
  # so no stale sidecar is left beside the replacement.
  replaced_paths <- function(staged) {
    names <- c(basename(path), staged)
    if (inherits(x, "terrio_rast")) {
      names <- c(names, paste0(basename(path), c(".aux.xml", ".msk", ".ovr")))
    } else if (tolower(tools::file_ext(path)) == "shp") {
      stem <- tools::file_path_sans_ext(basename(path))
      names <- c(names, paste0(stem, ".", c("shx", "dbf", "prj", "cpg", "qix", "sbn", "sbx", "qpj")))
    }
    out <- file.path(parent_dir, unique(names))
    out[file.exists(out) | dir.exists(out)]
  }

  commit_staged <- function() {
    if (!use_staging) {
      .mdim_bump_path_gen(path)
      return(invisible(path))
    }
    staged <- list.files(stage_dir, all.files = TRUE, no.. = TRUE)
    if (!length(staged)) {
      stop(sprintf("The writer produced no output for '%s'; the existing target was left in place.", path), call. = FALSE)
    }
    old <- replaced_paths(staged)
    for (d in old[dir.exists(old)]) {
      zarr_markers <- file.path(d, c("zarr.json", ".zgroup", ".zarray"))
      if (!any(file.exists(zarr_markers))) {
        stop(sprintf("Refusing to replace existing non-Zarr directory '%s' at commit time.", d), call. = FALSE)
      }
    }
    backup_dir <- tempfile(pattern = paste0(".terrio_bak_", basename(path), "_"), tmpdir = parent_dir)
    if (length(old) && !dir.create(backup_dir)) {
      stop(sprintf("Failed to back up existing target '%s' before staged replacement.", path), call. = FALSE)
    }
    backups <- file.path(backup_dir, basename(old))
    restore <- function(moved_new) {
      unlink(moved_new, recursive = TRUE)
      back <- file.exists(backups) | dir.exists(backups)
      ok <- all(file.rename(backups[back], old[back]))
      if (ok) unlink(backup_dir, recursive = TRUE) else keep_staged <<- TRUE
      ok
    }
    if (length(old) && !all(file.rename(old, backups))) {
      restore(character())
      stop(sprintf("Failed to back up existing target '%s' before staged replacement.", path), call. = FALSE)
    }
    dest <- file.path(parent_dir, staged)
    if (!all(file.rename(file.path(stage_dir, staged), dest))) {
      if (!restore(dest)) {
        stop(
          sprintf("Failed to replace '%s'; original files preserved in '%s' and staged output in '%s'.", path, backup_dir, stage_dir),
          call. = FALSE
        )
      }
      stop(sprintf("Failed to replace '%s' from staged output; original target restored.", path), call. = FALSE)
    }
    unlink(backup_dir, recursive = TRUE)
    .mdim_bump_path_gen(path)
    invisible(path)
  }

  write_fn(write_target)
  commit_staged()
}

.split_kv_options <- function(options, arg_name = "creation_options") {
  if (is.null(options)) {
    return(list(keys = character(), vals = character()))
  }
  if (is.list(options) && !is.data.frame(options)) {
    if (!length(options)) {
      return(list(keys = character(), vals = character()))
    }
    nms <- names(options)
    if (is.null(nms) || anyNA(nms) || any(!nzchar(nms))) {
      stop(sprintf("`%s` must be a named list, named vector, or `'KEY=VALUE'` character strings.", arg_name), call. = FALSE)
    }
    vals <- vapply(options, function(v) {
      if (is.null(v) || !is.atomic(v) || length(v) != 1L || is.na(v)) {
        stop(sprintf("each value in `%s` must be one non-missing string, number, or logical.", arg_name), call. = FALSE)
      }
      if (is.numeric(v)) format(v, scientific = FALSE, digits = 15L, trim = TRUE) else as.character(v)
    }, character(1L), USE.NAMES = FALSE)
    return(list(keys = as.character(nms), vals = vals))
  }
  if (!is.atomic(options) || anyNA(options)) {
    stop(sprintf("`%s` must be a named list, named vector, or `'KEY=VALUE'` character strings.", arg_name), call. = FALSE)
  }
  if (!length(options)) {
    return(list(keys = character(), vals = character()))
  }
  nms <- names(options)
  if (!is.null(nms)) {
    if (anyNA(nms)) {
      stop(sprintf("`%s` names must not contain `NA`.", arg_name), call. = FALSE)
    }
    if (all(nzchar(nms))) {
      vals <- if (is.numeric(options)) {
        vapply(unname(options), function(v) format(v, scientific = FALSE, digits = 15L, trim = TRUE), character(1L))
      } else {
        as.character(unname(options))
      }
      return(list(keys = as.character(nms), vals = vals))
    }
    if (any(nzchar(nms))) {
      stop(sprintf("`%s` must not mix named and unnamed entries.", arg_name), call. = FALSE)
    }
  }
  if (!is.character(options)) {
    stop(sprintf("`%s` must be a named list, named vector, or `'KEY=VALUE'` character strings.", arg_name), call. = FALSE)
  }
  # Also accept "KEY=VALUE" strings
  eq <- regexpr("=", options, fixed = TRUE)
  if (any(eq <= 1L)) {
    stop(sprintf("`%s` must be a named list, named vector, or `'KEY=VALUE'` character strings.", arg_name), call. = FALSE)
  }
  list(
    keys = substr(options, 1L, eq - 1L),
    vals = substring(options, eq + 1L)
  )
}

.split_creation_options <- function(options) {
  .split_kv_options(options, "creation_options")
}
