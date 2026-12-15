# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

.new_terrio_rast <- function(
    handle,
    path = NULL,
    raw = NULL,
    raw_name = "packed.tif",
    sparse = NULL,
    fetch_fn = NULL,
    sparse_objs = NULL,
    fetch_obj_fn = NULL,
    names_override = NULL,
    crs_override = NULL) {
  env <- new.env(parent = emptyenv())
  env$handle <- handle
  env$path <- path
  env$raw <- raw
  env$raw_name <- raw_name
  env$sparse <- sparse
  env$fetch_fn <- fetch_fn
  env$sparse_objs <- sparse_objs
  env$fetch_obj_fn <- fetch_obj_fn
  env$names_override <- names_override
  env$crs_override <- crs_override
  class(env) <- "terrio_rast"
  env
}

.rast_handle <- function(x) {
  if (!inherits(x, "terrio_rast")) {
    stop("Expected a `terrio_rast` object.", call. = FALSE)
  }
  if (.tr_xptr_dead(x$handle)) {
    if (!is.null(x$raw) && is.raw(x$raw)) {
      rnm <- if (!is.null(x$raw_name) && nzchar(x$raw_name)) x$raw_name else "packed.tif"
      h <- TrRast$open_bytes(x$raw, rnm, TRUE)
    } else if (!is.null(x$path) && nzchar(x$path) && (file.exists(x$path) || dir.exists(x$path))) {
      h <- TrRast$open_path(x$path, TRUE)
    } else {
      stop(
        "External pointer in `terrio_rast` is expired (e.g. after `readRDS()`). ",
        "Call `tr_pack(r)` before `saveRDS(r, ...)` for in-memory rasters.",
        call. = FALSE
      )
    }
    if (!is.null(x$crs_override)) {
      h <- h$with_crs(as.character(x$crs_override)[1L])
    }
    if (!is.null(x$names_override)) {
      h <- h$with_band_names(as.character(x$names_override))
    }
    x$handle <- h
  }
  x$handle
}

.with_rast_io <- function(x, op_fn) {
  h <- .rast_handle(x)
  if (!is.null(x$sparse) && !is.null(x$fetch_fn)) {
    .tr_sparse_drive(x$sparse, x$fetch_fn, function() op_fn(h))
  } else if (!is.null(x$sparse_objs) && !is.null(x$fetch_obj_fn)) {
    .tr_sparse_objects_drive(x$sparse_objs, x$fetch_obj_fn, function() op_fn(h))
  } else {
    op_fn(h)
  }
}

#' Open or Construct a 'terrio' Raster (`terrio_rast`)
#'
#' Opens a local raster file (`GeoTIFF`, `COG`, `Zarr` v2/v3, `GeoZarr`,
#' `AAIGrid` `.asc`, `ENVI`, `EHdr` `.bil`/`.flt`, `PNG`, `JPEG`, `WebP`,
#' `VRT`, `SRTMHGT`, `PMTiles`, `MBTiles`), streams a remote `http(s)://` Cloud
#' Optimized GeoTIFF via zero-TLS `SparseFile` byte-range requests, decodes an
#' in-memory `raw` byte vector, or constructs an in-memory raster from a
#' `matrix`, 3D `array`, or `terra::SpatRaster`.
#'
#' @param x A file path, `http(s)://` URL, `raw` byte vector, numeric `matrix`,
#'   3D numeric `array` (`c(nrow, ncol, nlyr)`), or `SpatRaster`.
#' @param ... Additional arguments passed to methods.
#' @param lazy Logical; when `TRUE` (default), opens window-capable formats
#'   lazily without decoding full pixel arrays into memory.
#' @param ext Numeric vector `c(xmin, xmax, ymin, ymax)` or `terrio_ext` when
#'   constructing from a `matrix` or `array`. Defaults to `c(0, ncol, 0, nrow)`.
#' @param crs Coordinate reference system string (`"EPSG:4326"`, WKT, PROJ, or
#'   PROJJSON) when constructing from a `matrix` or `array`.
#' @param nodata Optional numeric nodata sentinel value.
#' @param names Optional character vector of band names.
#' @param data_type Storage pixel type for matrix/array inputs (default
#'   `"float64"`, or `"float32"`, `"int16"`, `"uint8"`, etc.).
#' @param name Virtual filename hint (e.g. `"memory.tif"`) when `x` is a `raw`
#'   vector.
#' @param fetch_fn Optional custom range fetcher `function(offset, length)`
#'   returning `raw` bytes (used with `file_size` for custom cloud transports or
#'   offline testing).
#' @param file_size Total byte size of the remote resource when supplying a
#'   custom `fetch_fn` without HTTP probing.
#' @param headers Optional named character vector of HTTP headers (e.g. bearer
#'   tokens) for remote URLs.
#' @return An object of class `"terrio_rast"`.
#' @export
#' @examples
#' m <- matrix(seq_len(12), nrow = 3, ncol = 4, byrow = TRUE)
#' r <- tr_rast(m, ext = c(xmin = -100, ymin = 18, xmax = -96, ymax = 21), crs = "EPSG:4326", names = "elev")
#' r
#' dim(r)
#' tr_ext(r)
tr_rast <- function(
    x,
    ...,
    lazy = TRUE,
    ext = NULL,
    crs = "",
    nodata = NA_real_,
    names = NULL,
    data_type = "float64",
    name = "memory.tif",
    fetch_fn = NULL,
    file_size = NULL,
    headers = NULL) {
  if (inherits(x, "terrio_rast")) {
    return(x)
  }
  if (inherits(x, "SpatRaster")) {
    return(as_terrio(x))
  }
  if (is.raw(x)) {
    nm <- as.character(name)[1L]
    h <- TrRast$open_bytes(x, nm, isTRUE(lazy))
    return(.new_terrio_rast(h, raw = x, raw_name = nm))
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
      stop("Array inputs to `tr_rast()` must be 2D (`matrix`) or 3D (`array`).", call. = FALSE)
    }
    ext_num <- if (is.null(ext)) {
      c(0.0, as.double(nc), 0.0, as.double(nr))
    } else {
      .ext_terra_order(ext) %||%
        stop("`ext` must be a named numeric vector `c(xmin = , ymin = , xmax = , ymax = )`, `terra::ext()`, or `sf::st_bbox()`.", call. = FALSE)
    }
    dx <- (ext_num[2L] - ext_num[1L]) / nc
    dy <- (ext_num[4L] - ext_num[3L]) / nr
    gt <- c(ext_num[1L], dx, 0.0, ext_num[4L], 0.0, -dy)
    bnames <- if (is.null(names)) {
      if (!is.null(dimnames(x)) && length(dims) == 3L && !is.null(dimnames(x)[[3L]])) {
        as.character(dimnames(x)[[3L]])
      } else {
        paste0("lyr.", seq_len(nb))
      }
    } else {
      as.character(names)
    }
    has_nd <- !is.na(nodata)
    nd_val <- if (has_nd) as.double(nodata)[1L] else -9999.0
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
      as.character(data_type)[1L]
    )
    return(.new_terrio_rast(h))
  }
  if (is.character(x) && length(x) >= 1L) {
    if (length(x) > 1L) {
      stop("Pass a single file path or URL to `tr_rast()`.", call. = FALSE)
    }
    src <- x[1L]
    if (!is.null(fetch_fn) || .tr_is_url(src)) {
      url <- .tr_clean_url(src)
      total_len <- if (!is.null(file_size)) {
        as.double(file_size)[1L]
      } else {
        .tr_default_head_length(url, headers = headers)
      }
      cb <- if (!is.null(fetch_fn)) {
        fetch_fn
      } else {
        function(offset, length) .tr_default_fetch_range(url, offset, length, headers = headers)
      }
      sp <- TrSparse$new(total_len, 65536.0)
      h <- .tr_sparse_drive(sp, cb, function() TrRast$from_sparse(sp))
      return(.new_terrio_rast(h, path = url, sparse = sp, fetch_fn = cb))
    }
    # Preserve GDAL-style subdataset syntax such as ZARR:"store.zarr":/arr
    norm_path <- if (file.exists(src)) normalizePath(src, mustWork = TRUE) else src
    h <- TrRast$open_path(norm_path, isTRUE(lazy))
    return(.new_terrio_rast(h, path = norm_path))
  }
  stop(sprintf("Cannot construct `terrio_rast` from object of class '%s'.", class(x)[1L]), call. = FALSE)
}

#' Pack a 'terrio' Object into Embedded Bytes for `saveRDS()` Persistence
#'
#' Returns a new byte-backed `terrio_rast` or `terrio_vect` containing
#' compressed embedded `raw` bytes (`DEFLATE` GeoTIFF for rasters, `FlatGeobuf`
#' for vectors) with an independent in-memory handle. The returned object works
#' immediately in the active R session without mutating `x` and transparently
#' rehydrates its external pointer after `saveRDS()` and `readRDS()`.
#'
#' @param x A `terrio_rast` or `terrio_vect`.
#' @return A new byte-backed `terrio_rast` or `terrio_vect`.
#' @export
#' @examples
#' r <- tr_rast(matrix(1:9, 3, 3), crs = "EPSG:4326")
#' rp <- tr_pack(r)
#' tf <- tempfile(fileext = ".rds")
#' saveRDS(rp, tf)
#' r2 <- readRDS(tf)
#' dim(r2)
#' unlink(tf)
tr_pack <- function(x) {
  if (inherits(x, "terrio_rast")) {
    raw_bytes <- tr_write_bytes(x, name = "packed.tif", compress = "DEFLATE")
    h_new <- TrRast$open_bytes(raw_bytes, "packed.tif", TRUE)
    return(.new_terrio_rast(h_new, raw = raw_bytes, raw_name = "packed.tif"))
  }
  if (inherits(x, "terrio_vect")) {
    raw_bytes <- tr_write_bytes(x, name = "packed.fgb", driver = "FlatGeobuf")
    h_new <- TrVect$open_bytes(raw_bytes, "packed.fgb", "", numeric(), 0L, -1L)
    return(.new_terrio_vect(h_new, raw = raw_bytes, raw_name = "packed.fgb"))
  }
  stop("`tr_pack()` supports `terrio_rast` and `terrio_vect`.", call. = FALSE)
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
    path = x$path,
    raw = x$raw,
    raw_name = x$raw_name %||% "packed.tif",
    sparse = x$sparse,
    fetch_fn = x$fetch_fn,
    sparse_objs = x$sparse_objs,
    fetch_obj_fn = x$fetch_obj_fn,
    names_override = nms,
    crs_override = x$crs_override
  )
}

#' @export
print.terrio_rast <- function(x, ...) {
  h <- .rast_handle(x)
  d <- h$dims()
  ext <- h$extent()
  res <- h$res()
  crs <- h$crs_info()
  drv <- h$driver_name()
  dt <- h$data_type()
  lazy <- h$is_lazy()
  bnames <- h$band_names()

  cat(sprintf(
    "<terrio_rast> [%s | %s | %s]\n",
    drv,
    dt,
    if (lazy) "lazy-windowed" else "in-memory"
  ))
  cat(sprintf("  dimensions : %d, %d, %d  (nrow, ncol, nlyr)\n", d[1L], d[2L], d[3L]))
  cat(sprintf("  resolution : %.6g, %.6g  (x, y)\n", res[1L], res[2L]))
  cat(sprintf(
    "  extent     : %.6g, %.6g, %.6g, %.6g  (xmin, ymin, xmax, ymax)\n",
    ext[1L], ext[3L], ext[2L], ext[4L]
  ))
  crs_lbl <- if (nzchar(crs$input)) crs$input else if (!is.na(crs$epsg)) paste0("EPSG:", crs$epsg) else "(none)"
  cat(sprintf("  coord. ref.: %s\n", crs_lbl))
  shown_names <- if (length(bnames) > 6L) c(bnames[1:6], "...") else bnames
  cat(sprintf("  names      : %s\n", paste(shown_names, collapse = ", ")))
  if (!is.null(x$sparse)) {
    st <- x$sparse$stats()
    cat(sprintf(
      "  sparse HTTP: %.1f KiB fetched across %d range request(s)\n",
      st$bytes_fetched / 1024,
      as.integer(st$num_requests)
    ))
  }
  invisible(x)
}

#' Extract Pixel Values from a `terrio_rast`
#'
#' Reads pixel values from a `terrio_rast` as a vector, cell-by-band matrix
#' (matching `terra::values(r, mat = TRUE)`), or 3D R array (`c(nrow, ncol, nlyr)`).
#'
#' @param x A `terrio_rast`.
#' @param mat Logical; if `TRUE`, returns a `(nrow * ncol) x nlyr` matrix
#'   ordered row-major by cell.
#' @param array Logical; if `TRUE`, returns a 3D `array` with dimension
#'   `c(nrow, ncol, nlyr)`.
#' @param unscale Logical; apply band scale/offset metadata when `TRUE`
#'   (default).
#' @return A numeric vector, matrix, or 3D array with nodata mapped to `NA`.
#' @export
#' @examples
#' r <- tr_rast(matrix(1:6, nrow = 2, ncol = 3, byrow = TRUE))
#' tr_values(r, mat = TRUE)
tr_values <- function(x, mat = FALSE, array = FALSE, unscale = TRUE) {
  d <- dim(x)
  vals <- .with_rast_io(x, function(h) h$values(isTRUE(unscale)))
  if (isTRUE(array)) {
    arr <- array(vals, dim = c(d[2L], d[1L], d[3L]))
    out <- aperm(arr, c(2L, 1L, 3L))
    dimnames(out) <- list(NULL, NULL, names(x))
    return(out)
  }
  if (isTRUE(mat)) {
    ncells <- prod(as.double(d[1:2]))
    if (ncells > .Machine$integer.max) {
      stop("Raster cell count exceeds 32-bit R matrix row limit; read by window with `tr_window()`.", call. = FALSE)
    }
    m <- matrix(vals, nrow = as.integer(ncells), ncol = d[3L])
    colnames(m) <- names(x)
    return(m)
  }
  vals
}

#' @export
as.array.terrio_rast <- function(x, ...) {
  tr_values(x, array = TRUE)
}

#' @export
as.matrix.terrio_rast <- function(x, wide = FALSE, ...) {
  d <- dim(x)
  if (isTRUE(wide) && d[3L] == 1L) {
    arr <- tr_values(x, array = TRUE)
    return(matrix(arr, nrow = d[1L], ncol = d[2L]))
  }
  tr_values(x, mat = TRUE)
}

#' @export
`[.terrio_rast` <- function(x, i, j, k, ..., drop = FALSE) {
  d <- dim(x)
  n_args <- nargs() - !missing(drop)
  # Single-index `r[bands]` selects bands (pipe-friendly)
  if (n_args == 2L && !missing(i)) {
    bands <- .resolve_band_indices(x, i)
    return(tr_window(x, 0L, 0L, d[2L], d[1L], bands = bands, unscale = FALSE))
  }
  rows <- if (missing(i)) seq_len(d[1L]) else .validate_pos_indices(i, d[1L], "row")
  cols <- if (missing(j)) seq_len(d[2L]) else .validate_pos_indices(j, d[2L], "column")
  bands <- if (missing(k)) NULL else .resolve_band_indices(x, k)
  if (!length(rows) || !length(cols)) {
    stop("Row and column selections must be non-empty.", call. = FALSE)
  }
  if (any(diff(rows) != 1L) || any(diff(cols) != 1L)) {
    stop("Contiguous window slices are required for `[` on `terrio_rast`; use `tr_window()` or `tr_crop()`.", call. = FALSE)
  }
  tr_window(
    x,
    col_off = min(cols) - 1L,
    row_off = min(rows) - 1L,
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
  tr_window(x, 0L, 0L, d[2L], d[1L], bands = bands, unscale = FALSE)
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
#' Query bounding extent (`c(xmin, xmax, ymin, ymax)`), pixel resolution
#' (`c(xres, yres)`), coordinate reference system metadata, overview pyramid
#' levels, or structured dataset metadata (`terrio::info`).
#'
#' @param x A `terrio_rast`, `terrio_vect`, `terrio_cube`, `terrio_tiles`, or
#'   file path.
#' @param stats Logical; compute band min/max/mean/sd statistics in `tr_info()`.
#' @return
#' - `tr_ext()`: Named numeric vector `c(xmin, xmax, ymin, ymax)` of class
#'   `"terrio_ext"`.
#' - `tr_res()`: Named numeric vector `c(xres, yres)`.
#' - `tr_crs()`: Named list of class `"terrio_crs"` containing `input`, `wkt`,
#'   `proj4`, `projjson`, `epsg`, `is_geographic`, and `is_empty`.
#' - `tr_overviews()`: `data.frame` of overview `(width, height)` levels.
#' - `tr_info()`: Parsed metadata list (or raw JSON list if `jsonlite` is not
#'   installed).
#' @export
#' @examples
#' r <- tr_rast(matrix(1:16, 4, 4), ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:4326")
#' tr_ext(r)
#' tr_res(r)
#' tr_crs(r)$epsg
tr_ext <- function(x) {
  v <- .ext_internal(x)
  vals <- c(xmin = v[1L], ymin = v[3L], xmax = v[2L], ymax = v[4L])
  class(vals) <- c("terrio_ext", "numeric")
  vals
}

# Internal extent in terra order `c(xmin, xmax, ymin, ymax)`, as the Rust glue expects.
.ext_internal <- function(x) {
  if (inherits(x, "terrio_rast")) {
    .rast_handle(x)$extent()
  } else if (inherits(x, "terrio_vect")) {
    .vect_handle(x)$extent()
  } else if (inherits(x, "terrio_tiles")) {
    .tiles_handle(x)$info()$extent
  } else {
    .ext_terra_order(x) %||%
      stop(sprintf("`tr_ext()` is not defined for class '%s'.", class(x)[1L]), call. = FALSE)
  }
}

# Normalize an extent-like object to terra order `c(xmin, xmax, ymin, ymax)` for internal
# use, or `NULL` if `x` is not extent-like. `terra::ext()`, `sf::st_bbox()`, `terrio_ext` and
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
      "or pass `terra::ext()`, `sf::st_bbox()` or a `terrio_ext`.",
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
print.terrio_ext <- function(x, ...) {
  cat(sprintf(
    "terrio_ext(xmin = %.8g, ymin = %.8g, xmax = %.8g, ymax = %.8g)\n",
    x[1L], x[2L], x[3L], x[4L]
  ))
  invisible(x)
}

#' @rdname tr_ext
#' @export
tr_res <- function(x) {
  vals <- .rast_handle(x)$res()
  names(vals) <- c("xres", "yres")
  vals
}

#' @rdname tr_ext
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

#' @export
print.terrio_crs <- function(x, ...) {
  if (isTRUE(x$is_empty)) {
    cat("<terrio_crs: empty>\n")
  } else {
    lbl <- if (nzchar(x$input)) x$input else "custom CRS"
    epsg_str <- if (!is.na(x$epsg)) sprintf(" [EPSG:%d]", x$epsg) else ""
    cat(sprintf("<terrio_crs: %s%s>\n", lbl, epsg_str))
  }
  invisible(x)
}

#' @rdname tr_ext
#' @param value Replacement CRS string (`"EPSG:XXXX"`, WKT, PROJ, or `""`).
#' @export
`tr_crs<-` <- function(x, value) {
  crs_str <- if (is.null(value) || is.na(value)) "" else as.character(value)[1L]
  if (inherits(x, "terrio_rast")) {
    h_new <- .rast_handle(x)$with_crs(crs_str)
    return(.new_terrio_rast(
      h_new,
      path = x$path,
      raw = x$raw,
      raw_name = x$raw_name %||% "packed.tif",
      sparse = x$sparse,
      fetch_fn = x$fetch_fn,
      sparse_objs = x$sparse_objs,
      fetch_obj_fn = x$fetch_obj_fn,
      names_override = x$names_override,
      crs_override = crs_str
    ))
  }
  if (inherits(x, "terrio_vect")) {
    h_new <- .vect_handle(x)$with_crs(crs_str)
    return(.clone_terrio_vect_meta(x, h_new, crs_override = crs_str))
  }
  stop("`tr_crs<-` supports `terrio_rast` and `terrio_vect`.", call. = FALSE)
}

#' @rdname tr_ext
#' @export
tr_overviews <- function(x) {
  ov <- .rast_handle(x)$overviews()
  data.frame(
    level = seq_along(ov$width) - 1L,
    width = ov$width,
    height = ov$height
  )
}

#' @rdname tr_ext
#' @export
tr_info <- function(x, stats = FALSE) {
  json <- if (inherits(x, "terrio_rast")) {
    .with_rast_io(x, function(h) h$info_json(isTRUE(stats)))
  } else if (inherits(x, "terrio_vect")) {
    .vect_handle(x)$info_json()
  } else if (inherits(x, "terrio_tiles")) {
    return(.tiles_handle(x)$info())
  } else if (inherits(x, "terrio_cube")) {
    ch <- .cube_handle(x)
    return(list(
      driver = ch$driver_name(),
      active_array = ch$active_array(),
      arrays = ch$array_paths(),
      dims = structure(ch$shape(), names = ch$dim_names()),
      data_type = ch$data_type()
    ))
  } else if (is.character(x) && length(x) == 1L) {
    p <- if (file.exists(x)) normalizePath(x, mustWork = TRUE) else x
    tr_info_path_impl(p, isTRUE(stats))
  } else {
    stop(sprintf("`tr_info()` is not defined for class '%s'.", class(x)[1L]), call. = FALSE)
  }
  if (requireNamespace("jsonlite", quietly = TRUE)) {
    jsonlite::fromJSON(json, simplifyVector = TRUE)
  } else {
    list(json = json)
  }
}

#' Validate Cloud Optimized GeoTIFF Structure
#'
#' Checks IFD ordering, tile block structure, and overview layout against the
#' `rio-cogeo` or `GDAL` Cloud Optimized GeoTIFF specification.
#'
#' @param x File path to a `.tif` file, `raw` GeoTIFF bytes, or a disk/raw-backed
#'   `terrio_rast`.
#' @param strict Logical; treat warnings as validation failures when `TRUE`.
#' @param profile Validation ruleset: `"rio-cogeo"` (default) or `"gdal"`.
#' @return A list of class `"terrio_cog_validation"` with elements `is_valid`,
#'   `errors`, `warnings`, and `overview_factors`.
#' @export
#' @examples
#' r <- tr_rast(matrix(runif(64), 8, 8), crs = "EPSG:4326")
#' raw_cog <- tr_write_bytes(r, "demo.tif", cog = TRUE)
#' tr_validate_cog(raw_cog)$is_valid
tr_validate_cog <- function(x, strict = FALSE, profile = c("rio-cogeo", "gdal")) {
  profile <- match.arg(profile)
  res <- if (is.raw(x)) {
    tr_validate_cog_bytes_impl(x, isTRUE(strict), profile)
  } else if (inherits(x, "terrio_rast")) {
    if (!is.null(x$raw)) {
      tr_validate_cog_bytes_impl(x$raw, isTRUE(strict), profile)
    } else if (!is.null(x$path) && file.exists(x$path)) {
      tr_validate_cog_path_impl(x$path, isTRUE(strict), profile)
    } else {
      stop("`tr_validate_cog()` requires a file path, raw bytes, or disk-backed `terrio_rast`.", call. = FALSE)
    }
  } else if (is.character(x) && length(x) == 1L) {
    tr_validate_cog_path_impl(normalizePath(x, mustWork = TRUE), isTRUE(strict), profile)
  } else {
    stop("`x` must be a file path, `raw` vector, or `terrio_rast`.", call. = FALSE)
  }
  class(res) <- "terrio_cog_validation"
  res
}

#' @export
print.terrio_cog_validation <- function(x, ...) {
  cat(sprintf(
    "<terrio_cog_validation: %s>\n",
    if (isTRUE(x$is_valid)) "VALID COG" else "INVALID COG"
  ))
  if (length(x$overview_factors)) {
    cat(sprintf("  overviews: %s\n", paste(x$overview_factors, collapse = ", ")))
  }
  if (length(x$errors)) {
    cat(sprintf("  errors   : %s\n", paste(x$errors, collapse = "; ")))
  }
  if (length(x$warnings)) {
    cat(sprintf("  warnings : %s\n", paste(x$warnings, collapse = "; ")))
  }
  invisible(x)
}

#' Lazy Window and Overview Pyramid Streaming
#'
#' `tr_window()` reads a rectangular pixel sub-window (`0`-based `col_off` and
#' `row_off`, matching GDAL/COG tile conventions) without decoding the full
#' raster. `tr_preview()` generates a downsampled overview raster capped at
#' `max_dim` pixels along its longest side, automatically selecting the best
#' COG/GeoZarr overview pyramid level.
#'
#' @param r A `terrio_rast`.
#' @param col_off,row_off Zero-based starting column and row offsets.
#' @param width,height Window width (columns) and height (rows) in pixels.
#' @param bands Optional 1-based integer band indices (or band names).
#' @param overview Optional 0-based overview pyramid level (`NULL` for full
#'   resolution).
#' @param unscale Logical; apply band scale/offset metadata when `TRUE`.
#' @return A `terrio_rast` covering the requested window or overview preview.
#' @export
#' @examples
#' r <- tr_rast(matrix(seq_len(100), 10, 10, byrow = TRUE), crs = "EPSG:4326")
#' w <- tr_window(r, col_off = 2, row_off = 3, width = 4, height = 5)
#' dim(w)
tr_window <- function(
    r,
    col_off,
    row_off,
    width,
    height,
    bands = NULL,
    overview = NULL,
    unscale = TRUE) {
  band_idx <- if (is.null(bands)) integer() else .resolve_band_indices(r, bands)
  ov_int <- if (is.null(overview)) -1L else as.integer(overview)[1L]
  h_sub <- .with_rast_io(r, function(h) {
    h$read_window(
      as.integer(col_off)[1L],
      as.integer(row_off)[1L],
      as.integer(width)[1L],
      as.integer(height)[1L],
      band_idx,
      ov_int,
      isTRUE(unscale)
    )
  })
  .new_terrio_rast(h_sub)
}

#' @rdname tr_window
#' @param max_dim Maximum output width or height in pixels (default `512L`).
#' @param method Resampling kernel (`"bilinear"`, `"nearest"`, `"cubic"`,
#'   `"cubicspline"`, `"lanczos"`, `"average"`, `"mode"`, `"min"`, `"max"`).
#' @export
tr_preview <- function(r, max_dim = 512L, method = "bilinear", bands = NULL) {
  d <- dim(r)
  nr <- d[1L]
  nc <- d[2L]
  max_dim <- as.integer(max_dim)[1L]
  if (max_dim <= 0L) {
    stop("`max_dim` must be a positive integer.", call. = FALSE)
  }
  scale <- min(1.0, max_dim / max(nr, nc))
  out_w <- max(1L, as.integer(round(nc * scale)))
  out_h <- max(1L, as.integer(round(nr * scale)))
  band_idx <- if (is.null(bands)) integer() else .resolve_band_indices(r, bands)
  h_prev <- .with_rast_io(r, function(h) {
    h$read_resampled(out_w, out_h, as.character(method)[1L], band_idx)
  })
  .new_terrio_rast(h_prev)
}

#' Read and Write Geospatial Datasets on Disk or In-Memory Raw Buffers
#'
#' `tr_open_bytes()` auto-detects and decodes an in-memory `raw` byte vector into
#' a `terrio_rast` or `terrio_vect`. `tr_write()` writes a `terrio_rast`,
#' `terrio_vect`, or `terrio_cube` to disk (including Cloud Optimized GeoTIFFs
#' via `cog = TRUE`, Zarr v2/v3, GeoZarr, FlatGeobuf, GeoPackage, Shapefile,
#' GeoJSON, PMTiles, and MBTiles). `tr_write_bytes()` encodes a dataset directly
#' into an R `raw` byte vector without touching the filesystem.
#'
#' @param raw_vec A `raw` byte vector containing an encoded raster or vector.
#' @param name Virtual filename with extension hint (e.g. `"tile.tif"`,
#'   `"features.fgb"`, `"poly.geojson"`).
#' @param lazy Logical; prefer lazy windowed reader for raster buffers.
#' @return
#' - `tr_open_bytes()`: A `terrio_rast` or `terrio_vect`.
#' - `tr_write()`: Invisibly returns the normalized output `path`.
#' - `tr_write_bytes()`: A `raw` vector.
#' @export
#' @examples
#' r <- tr_rast(matrix(1:16, 4, 4), crs = "EPSG:4326")
#' buf <- tr_write_bytes(r, "mem.tif", cog = TRUE)
#' r2 <- tr_open_bytes(buf, "mem.tif")
#' dim(r2)
tr_open_bytes <- function(raw_vec, name = "memory.tif", lazy = TRUE) {
  if (!is.raw(raw_vec)) {
    stop("`raw_vec` must be a `raw` vector.", call. = FALSE)
  }
  nm <- as.character(name)[1L]
  h_rast <- tryCatch(TrRast$open_bytes(raw_vec, nm, isTRUE(lazy)), error = function(e) NULL)
  if (!is.null(h_rast)) {
    return(.new_terrio_rast(h_rast, raw = raw_vec, raw_name = nm))
  }
  h_vect <- tryCatch(TrVect$open_bytes(raw_vec, nm, "", numeric(), 0L, -1L), error = function(e) NULL)
  if (!is.null(h_vect)) {
    return(.new_terrio_vect(h_vect, raw = raw_vec, raw_name = nm))
  }
  # Surface the primary diagnostic when neither opener recognizes the payload
  kind <- tr_detect_bytes_kind_impl(raw_vec, nm)
  if (identical(kind, "vector")) {
    h <- TrVect$open_bytes(raw_vec, nm, "", numeric(), 0L, -1L)
    return(.new_terrio_vect(h, raw = raw_vec, raw_name = nm))
  }
  h <- TrRast$open_bytes(raw_vec, nm, isTRUE(lazy))
  .new_terrio_rast(h, raw = raw_vec, raw_name = nm)
}

#' @rdname tr_open_bytes
#' @param x A `terrio_rast`, `terrio_vect`, or `terrio_cube`.
#' @param path Output file or directory path.
#' @param driver Optional explicit driver name (e.g. `"GTiff"`, `"COG"`,
#'   `"Zarr"`, `"FlatGeobuf"`, `"GPKG"`, `"GeoJSON"`, `"Shapefile"`). Inferred
#'   from `path` extension when `NULL`.
#' @param compress Optional compression codec for raster outputs (e.g.
#'   `"DEFLATE"`, `"ZSTD"`, `"LZW"`, `"NONE"`, `"WEBP"`, `"JPEG"`). When `NULL`
#'   (default), uses the target driver's native default (`"DEFLATE"` when
#'   `cog = TRUE`).
#' @param cog Logical; write a validated Cloud Optimized GeoTIFF when `TRUE`.
#' @param tile_size Optional internal TIFF/COG tile dimension (e.g. `256L` or
#'   `512L`).
#' @param overviews Optional integer vector of overview decimation factors (e.g.
#'   `c(2L, 4L, 8L)`).
#' @param options Optional named character vector of driver creation options
#'   (e.g. `c(FORMAT = "ZARR_V3", GEOREFERENCING_CONVENTION = "SPATIAL_PROJ")`).
#' @param overwrite Logical; remove existing target before writing (default
#'   `TRUE`).
#' @param all_layers Logical; when `TRUE` and `x` is a multi-layer
#'   `terrio_vect`, writes every layer in the dataset rather than only the
#'   active layer (for multi-layer drivers such as `GPKG`).
#' @export
tr_write <- function(
    x,
    path,
    driver = NULL,
    compress = NULL,
    cog = FALSE,
    tile_size = NULL,
    overviews = integer(),
    options = character(),
    overwrite = TRUE,
    all_layers = FALSE) {
  path <- path.expand(as.character(path)[1L])
  target_is_dir <- dir.exists(path)
  target_is_file <- !target_is_dir && file.exists(path)
  use_staging <- FALSE

  if (target_is_dir) {
    if (!isTRUE(overwrite)) {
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
    if (!isTRUE(overwrite)) {
      stop(sprintf("Output file '%s' already exists and `overwrite = FALSE`.", path), call. = FALSE)
    }
    src_path <- x$path
    if (is.character(src_path) && length(src_path) == 1L && nzchar(src_path) && file.exists(src_path) &&
        identical(normalizePath(src_path, mustWork = FALSE), normalizePath(path, mustWork = FALSE))) {
      use_staging <- TRUE
    } else {
      unlink(path)
    }
  }

  write_target <- if (use_staging) {
    parent_dir <- dirname(normalizePath(path, mustWork = FALSE))
    ext_sfx <- tools::file_ext(path)
    sfx <- if (nzchar(ext_sfx)) paste0(".", ext_sfx) else ""
    tempfile(pattern = paste0(".terrio_stage_", basename(path), "_"), tmpdir = parent_dir, fileext = sfx)
  } else {
    path
  }
  keep_staged <- FALSE
  if (use_staging) {
    on.exit(
      if (!keep_staged && (file.exists(write_target) || dir.exists(write_target))) {
        unlink(write_target, recursive = TRUE)
      },
      add = TRUE
    )
  }

  commit_staged <- function() {
    if (!use_staging) return(invisible(path))
    backup_path <- NULL
    if (dir.exists(path) || file.exists(path)) {
      parent_dir <- dirname(normalizePath(path, mustWork = FALSE))
      backup_path <- tempfile(pattern = paste0(".terrio_bak_", basename(path), "_"), tmpdir = parent_dir)
      if (!file.rename(path, backup_path)) {
        stop(sprintf("Failed to back up existing target '%s' before staged replacement.", path), call. = FALSE)
      }
    }
    if (!file.rename(write_target, path)) {
      if (!is.null(backup_path)) {
        if (!file.rename(backup_path, path)) {
          keep_staged <<- TRUE
          stop(
            sprintf(
              "Failed to replace '%s'; original backup preserved at '%s' and staged output preserved at '%s'.",
              path, backup_path, write_target
            ),
            call. = FALSE
          )
        }
      }
      stop(sprintf("Failed to replace '%s' from staged output '%s'; original target restored.", path, write_target), call. = FALSE)
    }
    if (!is.null(backup_path) && (file.exists(backup_path) || dir.exists(backup_path))) {
      unlink(backup_path, recursive = TRUE)
    }
    invisible(path)
  }

  drv <- if (is.null(driver)) "" else as.character(driver)[1L]
  co <- .split_creation_options(options)

  if (inherits(x, "terrio_rast")) {
    comp <- if (!is.null(compress)) as.character(compress)[1L] else if (isTRUE(cog)) "DEFLATE" else ""
    ts <- if (is.null(tile_size)) 0L else as.integer(tile_size)[1L]
    .with_rast_io(x, function(h) {
      h$write_path(
        write_target,
        drv,
        comp,
        isTRUE(cog),
        ts,
        as.integer(overviews),
        co$keys,
        co$vals
      )
    })
    return(commit_staged())
  }
  if (inherits(x, "terrio_vect")) {
    .vect_handle(x)$write_path(write_target, drv, co$keys, co$vals, isTRUE(all_layers))
    return(commit_staged())
  }
  if (inherits(x, "terrio_cube")) {
    .cube_handle(x)$write_zarr(write_target)
    return(commit_staged())
  }
  stop(sprintf("`tr_write()` is not defined for class '%s'.", class(x)[1L]), call. = FALSE)
}

#' @rdname tr_open_bytes
#' @export
tr_write_bytes <- function(
    x,
    name = NULL,
    driver = NULL,
    compress = NULL,
    cog = FALSE,
    tile_size = NULL,
    overviews = integer(),
    options = character()) {
  drv <- if (is.null(driver)) "" else as.character(driver)[1L]
  co <- .split_creation_options(options)

  if (inherits(x, "terrio_rast")) {
    nm <- if (is.null(name)) "memory.tif" else as.character(name)[1L]
    comp <- if (!is.null(compress)) as.character(compress)[1L] else if (isTRUE(cog)) "DEFLATE" else ""
    ts <- if (is.null(tile_size)) 0L else as.integer(tile_size)[1L]
    return(.with_rast_io(x, function(h) {
      h$write_bytes(
        nm,
        drv,
        comp,
        isTRUE(cog),
        ts,
        as.integer(overviews),
        co$keys,
        co$vals
      )
    }))
  }
  if (inherits(x, "terrio_vect")) {
    nm <- if (is.null(name)) "memory.geojson" else as.character(name)[1L]
    return(.vect_handle(x)$write_bytes(nm, drv))
  }
  stop(sprintf("`tr_write_bytes()` is not defined for class '%s'.", class(x)[1L]), call. = FALSE)
}

.split_creation_options <- function(options) {
  if (!length(options)) {
    return(list(keys = character(), vals = character()))
  }
  nms <- names(options)
  if (!is.null(nms) && all(nzchar(nms))) {
    return(list(keys = as.character(nms), vals = as.character(unname(options))))
  }
  # Also accept "KEY=VALUE" strings
  eq <- regexpr("=", options, fixed = TRUE)
  if (any(eq <= 1L)) {
    stop("`options` must be a named character vector or `'KEY=VALUE'` strings.", call. = FALSE)
  }
  list(
    keys = substr(options, 1L, eq - 1L),
    vals = substring(options, eq + 1L)
  )
}
