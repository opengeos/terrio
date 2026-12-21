# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

.mdim_local_source_path <- function(path) {
  if (is.null(path) || !nzchar(path)) {
    return(NULL)
  }
  if (file.exists(path) || dir.exists(path)) {
    return(normalizePath(path, mustWork = TRUE))
  }
  trimmed <- trimws(path)
  if (nchar(trimmed) > 5L && identical(toupper(substr(trimmed, 1L, 5L)), "ZARR:")) {
    rest <- substr(trimmed, 6L, nchar(trimmed))
    store <- if (startsWith(rest, "\"")) {
      after <- substr(rest, 2L, nchar(rest))
      qpos <- regexpr("\"", after, fixed = TRUE)[1L]
      if (qpos > 1L) substr(after, 1L, qpos - 1L) else ""
    } else {
      rest
    }
    if (nzchar(store) && (file.exists(store) || dir.exists(store))) {
      return(normalizePath(store, mustWork = TRUE))
    }
  }
  NULL
}

.mdim_source_stamp <- function(path) {
  if (is.null(path) || !nzchar(path) || (!file.exists(path) && !dir.exists(path))) {
    return(NULL)
  }
  targets <- if (dir.exists(path)) {
    markers <- file.path(path, c("zarr.json", ".zgroup", ".zarray", ".zmetadata"))
    c(path, markers[file.exists(markers)])
  } else {
    path
  }
  fi <- file.info(targets, extra_cols = FALSE)
  list(gen = .mdim_path_gen(path), files = fi[, c("isdir", "size", "mtime"), drop = FALSE])
}

.check_mdim_fresh <- function(x) {
  check_path <- if (!is.null(x$source_path)) x$source_path else x$path
  if (!is.null(x$source_stamp) && !is.null(check_path)) {
    cur <- .mdim_source_stamp(check_path)
    if (!identical(cur, x$source_stamp)) {
      stop(
        sprintf("The dataset source '%s' changed on disk since `tr_multidim()` opened it; reopen with `tr_multidim()`.", x$path),
        call. = FALSE
      )
    }
  }
}

.new_terrio_mdim <- function(handle, path = NULL, raw = NULL, zarr_store = NULL, source_path = NULL, source_stamp = NULL) {
  env <- new.env(parent = emptyenv())
  env$handle <- handle
  env$path <- path
  env$raw <- raw
  env$zarr_store <- zarr_store
  env$source_path <- source_path
  env$source_stamp <- source_stamp
  class(env) <- "terrio_mdim"
  env
}

.new_terrio_mdim_array <- function(handle, parent_mdim = NULL, array_path = NULL, ops = list()) {
  env <- new.env(parent = emptyenv())
  env$handle <- handle
  env$parent <- parent_mdim
  env$array_path <- array_path
  env$ops <- ops
  class(env) <- "terrio_mdim_array"
  env
}

.mdim_handle <- function(x) {
  if (!inherits(x, "terrio_mdim")) {
    stop("Expected a `terrio_mdim` object.", call. = FALSE)
  }
  if (.tr_xptr_dead(x$handle)) {
    if (!is.null(x$zarr_store) && is.list(x$zarr_store)) {
      h <- TrMdim$open_zarr_store(names(x$zarr_store), x$zarr_store)
    } else if (!is.null(x$raw) && is.raw(x$raw)) {
      h <- TrMdim$open_bytes(x$raw)
    } else if (!is.null(x$path) && nzchar(x$path)) {
      src_path <- .mdim_local_source_path(x$path)
      src_stamp <- .mdim_source_stamp(src_path)
      h <- tryCatch(TrMdim$open_path(x$path), error = function(e) {
        stop(sprintf(
          "Can't reopen this dataset's source '%s' after `readRDS()`: %s",
          .redact_url_query(x$path),
          .redact_url_query(conditionMessage(e))
        ), call. = FALSE)
      })
      x$source_path <- src_path
      x$source_stamp <- src_stamp
    } else {
      stop("This multidimensional dataset did not survive `saveRDS()`/`readRDS()`.", call. = FALSE)
    }
    x$handle <- h
  } else {
    .check_mdim_fresh(x)
  }
  x$handle
}

.replay_mdim_op <- function(h, op) {
  switch(op$kind,
    isel_axis = h$isel_axis(op$axis0, op$index0),
    isel_name = h$isel_name(op$dimension, op$index0),
    slice_axis = h$slice_axis(op$axis0, op$start0, op$count, op$step),
    slice_name = h$slice_name(op$dimension, op$start0, op$count, op$step),
    transpose_axes = h$transpose_axes(op$order0),
    transpose_names = h$transpose_names(op$names),
    stop(sprintf("Unknown multidimensional view operation '%s'.", op$kind), call. = FALSE)
  )
}

.mdim_array_handle <- function(x) {
  if (!inherits(x, "terrio_mdim_array")) {
    stop("Expected a `terrio_mdim_array` object.", call. = FALSE)
  }
  if (.tr_xptr_dead(x$handle)) {
    if (!is.null(x$parent) && !is.null(x$array_path)) {
      h <- .mdim_handle(x$parent)$array(x$array_path)
      for (op in x$ops) {
        h <- .replay_mdim_op(h, op)
      }
      x$handle <- h
    } else {
      stop(
        "This multidimensional array view did not survive `saveRDS()`/`readRDS()`. ",
        "Reopen the dataset with `tr_multidim()` and reselect the array.",
        call. = FALSE
      )
    }
  } else if (!is.null(x$parent)) {
    .check_mdim_fresh(x$parent)
  }
  x$handle
}

#' Open and Lazily Slice Multidimensional Datasets (Zarr / GeoZarr / NetCDF / HDF5)
#'
#' Opens a Zarr v2/v3 or GeoZarr store, a NetCDF-3/4 or HDF5 file, an in-memory
#' `raw` NetCDF/HDF5 buffer, or a named `list` of `raw` Zarr store entries as a
#' lazy multidimensional dataset (`terrio_mdim`). Array views (`terrio_mdim_array`)
#' index, slice, and transpose lazily without reading array payloads until
#' `as.array()` or `tr_read(..., unscale = FALSE)` is called; numeric reads
#' preserve packed source values (with `Int32` values equal to `-2147483648`
#' promoted to `double`, and `Int64`/`UInt64` values outside `[-2^53, 2^53]`
#' warning on conversion to `double`).
#'
#' @param x A file/Zarr path or URL, a `raw` vector (NetCDF/HDF5 bytes), or a
#'   named `list` of `raw` vectors representing Zarr key/value entries.
#' @param array Optional array path or name to select immediately, returning a
#'   `terrio_mdim_array` instead of a `terrio_mdim`.
#' @param dimension Dimension name (character) or 1-based axis position (integer).
#' @param index 1-based index along `dimension` for `tr_isel()` (drops that axis).
#' @param start 1-based starting index along `dimension` for `tr_slice()`.
#' @param count Number of elements to read along `dimension`.
#' @param step Positive stride along `dimension` (default `1L`).
#' @return
#' - `tr_multidim()`: A `"terrio_mdim"` (or `"terrio_mdim_array"` when `array` is given).
#'   Both `"terrio_mdim"` and `"terrio_mdim_array"` rehydrate across `saveRDS()`/`readRDS()`
#'   when backed by a file path, `raw` buffer, or Zarr `list`.
#' - `tr_arrays()`, `tr_groups()`: Character vectors of array or group paths.
#' - `tr_isel()`, `tr_slice()`: A lazy `"terrio_mdim_array"`.
#' - `tr_to_zarr_store()`: A named `list` of `raw` vectors encoding a Zarr v2
#'   snapshot of `x`.
#' @export
#' @examples
#' r <- tr_raster(array(seq_len(24), dim = c(3, 4, 2)),
#'                ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 3), crs = "EPSG:4326")
#' zdir <- tempfile(fileext = ".zarr")
#' tr_write(r, zdir, driver = "Zarr")
#' ds <- tr_multidim(zdir)
#' tr_arrays(ds)
#' a <- ds[[tr_arrays(ds)[1L]]]
#' dim(tr_isel(a, 1L, 1L))
#' unlink(zdir, recursive = TRUE)
tr_multidim <- function(x, array = NULL) {
  if (!is.null(array)) {
    if (!is.character(array) || length(array) != 1L || is.na(array) || !nzchar(array)) {
      stop("`array` must be a single non-empty array name or path.", call. = FALSE)
    }
  }
  if (inherits(x, "terrio_mdim")) {
    if (!is.null(array)) return(x[[array]])
    return(x)
  }
  ds <- if (is.list(x) && !is.data.frame(x)) {
    nms <- names(x)
    if (is.null(nms) || any(is.na(nms) | !nzchar(nms))) {
      stop("Zarr store `list` inputs must be named with non-empty relative object keys.", call. = FALSE)
    }
    if (anyDuplicated(nms)) {
      stop("Zarr store `list` inputs must have unique object keys.", call. = FALSE)
    }
    if (!all(vapply(x, is.raw, logical(1L)))) {
      stop("Zarr store `list` values must all be `raw` byte vectors.", call. = FALSE)
    }
    h <- TrMdim$open_zarr_store(nms, x)
    .new_terrio_mdim(h, zarr_store = x)
  } else if (is.raw(x)) {
    h <- TrMdim$open_bytes(x)
    .new_terrio_mdim(h, raw = x)
  } else if (is.character(x) && length(x) == 1L && !is.na(x) && nzchar(trimws(x))) {
    norm_path <- if (file.exists(x) || dir.exists(x)) normalizePath(x, mustWork = TRUE) else x
    src_path <- .mdim_local_source_path(norm_path)
    src_stamp <- .mdim_source_stamp(src_path)
    h <- TrMdim$open_path(norm_path)
    .new_terrio_mdim(h, path = norm_path, source_path = src_path, source_stamp = src_stamp)
  } else {
    stop("`x` must be a path/URL, a `raw` NetCDF/HDF5 vector, or a named `list` of `raw` Zarr entries.", call. = FALSE)
  }
  if (!is.null(array)) {
    return(ds[[array]])
  }
  ds
}

#' @rdname tr_multidim
#' @export
tr_arrays <- function(x) {
  .mdim_handle(x)$array_paths()
}

#' @rdname tr_multidim
#' @export
tr_groups <- function(x) {
  .mdim_handle(x)$group_paths()
}

#' @rdname tr_multidim
#' @export
tr_to_zarr_store <- function(x) {
  .mdim_handle(x)$to_zarr_store()
}

#' @export
names.terrio_mdim <- function(x) {
  .mdim_handle(x)$array_paths()
}

#' @export
`[[.terrio_mdim` <- function(x, i) {
  if (!is.character(i) || length(i) != 1L || is.na(i) || !nzchar(i)) {
    stop("Array subscript must be a single non-empty array name or path.", call. = FALSE)
  }
  h <- .mdim_handle(x)$array(i)
  .new_terrio_mdim_array(h, parent_mdim = x, array_path = h$path())
}

#' @export
print.terrio_mdim <- function(x, ...) {
  cat("<terrio_mdim>\n")
  cat(.mdim_handle(x)$info_text())
  invisible(x)
}

.resolve_mdim_array <- function(x) {
  if (inherits(x, "terrio_mdim_array")) return(x)
  if (inherits(x, "terrio_mdim")) {
    arrs <- tr_arrays(x)
    if (length(arrs) == 1L) return(x[[arrs[1L]]])
    stop(
      sprintf("Dataset has %d arrays; select one with `ds[[name]]` (%s).", length(arrs), paste(arrs, collapse = ", ")),
      call. = FALSE
    )
  }
  stop("Expected a `terrio_mdim_array` or single-array `terrio_mdim`.", call. = FALSE)
}

.check_mdim_scalar_int <- function(val, arg_name, min_val) {
  if (!is.numeric(val) || is.logical(val) || length(val) != 1L ||
      !is.finite(val) || val != floor(val) || val < min_val || val > .Machine$integer.max) {
    stop(sprintf("`%s` must be a single integer >= %d.", arg_name, min_val), call. = FALSE)
  }
  as.integer(val)
}

.check_mdim_dimension <- function(arr, dimension) {
  if (is.numeric(dimension) && !is.logical(dimension)) {
    idx <- .check_mdim_scalar_int(dimension, "dimension", 1L)
    nd <- length(dim(arr))
    if (nd == 0L) {
      stop("Cannot index a 0-dimensional scalar array.", call. = FALSE)
    }
    if (idx > nd) {
      stop(sprintf("Axis %d out of range (1..%d).", idx, nd), call. = FALSE)
    }
    return(list(is_axis = TRUE, axis0 = idx - 1L))
  }
  if (is.character(dimension) && length(dimension) == 1L && !is.na(dimension) && nzchar(dimension)) {
    return(list(is_axis = FALSE, name = dimension))
  }
  stop("`dimension` must be a single non-empty dimension name (character) or 1-based axis index (integer).", call. = FALSE)
}

#' @rdname tr_multidim
#' @export
tr_isel <- function(x, dimension, index) {
  arr <- .resolve_mdim_array(x)
  h <- .mdim_array_handle(arr)
  dim_spec <- .check_mdim_dimension(arr, dimension)
  idx1 <- .check_mdim_scalar_int(index, "index", 1L)
  idx0 <- idx1 - 1L
  if (dim_spec$is_axis) {
    h_new <- h$isel_axis(dim_spec$axis0, idx0)
    op <- list(kind = "isel_axis", axis0 = dim_spec$axis0, index0 = idx0)
  } else {
    h_new <- h$isel_name(dim_spec$name, idx0)
    op <- list(kind = "isel_name", dimension = dim_spec$name, index0 = idx0)
  }
  .new_terrio_mdim_array(h_new, parent_mdim = arr$parent, array_path = arr$array_path, ops = c(arr$ops, list(op)))
}

#' @rdname tr_multidim
#' @export
tr_slice <- function(x, dimension, start, count, step = 1L) {
  arr <- .resolve_mdim_array(x)
  h <- .mdim_array_handle(arr)
  dim_spec <- .check_mdim_dimension(arr, dimension)
  st1 <- .check_mdim_scalar_int(start, "start", 1L)
  cnt <- .check_mdim_scalar_int(count, "count", 0L)
  stp <- .check_mdim_scalar_int(step, "step", 1L)
  st0 <- st1 - 1L
  if (dim_spec$is_axis) {
    h_new <- h$slice_axis(dim_spec$axis0, st0, cnt, stp)
    op <- list(kind = "slice_axis", axis0 = dim_spec$axis0, start0 = st0, count = cnt, step = stp)
  } else {
    h_new <- h$slice_name(dim_spec$name, st0, cnt, stp)
    op <- list(kind = "slice_name", dimension = dim_spec$name, start0 = st0, count = cnt, step = stp)
  }
  .new_terrio_mdim_array(h_new, parent_mdim = arr$parent, array_path = arr$array_path, ops = c(arr$ops, list(op)))
}

#' @export
dim.terrio_mdim_array <- function(x) {
  .mdim_array_handle(x)$shape()
}

#' @export
names.terrio_mdim_array <- function(x) {
  .mdim_array_handle(x)$dim_names()
}

#' @export
aperm.terrio_mdim_array <- function(a, perm = NULL, ...) {
  dots <- list(...)
  if (length(dots)) {
    dn <- names(dots)
    if (is.null(dn) || any(!nzchar(dn)) || length(setdiff(dn, "resize")) > 0L) {
      stop("Unused argument(s) passed to `aperm()`.", call. = FALSE)
    }
    if (!isTRUE(dots$resize)) {
      stop("`resize = FALSE` is not supported for lazy `terrio_mdim_array` views; materialize with `as.array()` first.", call. = FALSE)
    }
  }
  h <- .mdim_array_handle(a)
  shp <- h$shape()
  if (is.null(perm)) {
    order0 <- rev(seq_along(shp)) - 1L
    h_new <- h$transpose_axes(order0)
    op <- list(kind = "transpose_axes", order0 = order0)
  } else if (is.character(perm)) {
    if (anyNA(perm) || any(!nzchar(perm))) {
      stop("Dimension names in `perm` must be non-empty strings.", call. = FALSE)
    }
    h_new <- h$transpose_names(perm)
    op <- list(kind = "transpose_names", names = perm)
  } else if (is.numeric(perm) && !is.logical(perm)) {
    if (anyNA(perm) || any(!is.finite(perm)) || any(perm != floor(perm)) ||
        any(perm < 1 | perm > length(shp))) {
      stop(sprintf("`perm` axis indices must be integers in 1..%d.", length(shp)), call. = FALSE)
    }
    order0 <- as.integer(perm) - 1L
    h_new <- h$transpose_axes(order0)
    op <- list(kind = "transpose_axes", order0 = order0)
  } else {
    stop("`perm` must be `NULL`, a character vector of dimension names, or an integer permutation.", call. = FALSE)
  }
  .new_terrio_mdim_array(h_new, parent_mdim = a$parent, array_path = a$array_path, ops = c(a$ops, list(op)))
}

#' @export
as.array.terrio_mdim_array <- function(x, ...) {
  buf <- .mdim_array_handle(x)$read_buffer()
  if (isTRUE(buf$inexact_int64)) {
    warning("64-bit integer array contains values outside [-2^53, 2^53]; precision is lost in R `double` representation.", call. = FALSE)
  }
  shp <- buf$shape
  dnames <- buf$dims
  if (!length(shp)) {
    return(buf$values)
  }
  dn <- replicate(length(shp), NULL, simplify = FALSE)
  names(dn) <- dnames
  if (length(shp) == 1L) {
    arr <- array(buf$values, dim = shp)
    dimnames(arr) <- dn
    return(arr)
  }
  arr_rev <- array(buf$values, dim = rev(shp))
  arr <- aperm(arr_rev, rev(seq_along(shp)))
  dimnames(arr) <- dn
  arr
}

#' @export
print.terrio_mdim_array <- function(x, ...) {
  h <- .mdim_array_handle(x)
  shp <- h$shape()
  dnames <- h$dim_names()
  cat(sprintf("<terrio_mdim_array> %s [%s]\n", h$path(), h$dtype()))
  dim_desc <- paste(sprintf("%s=%d", dnames, shp), collapse = " x ")
  cat(sprintf("Shape: %s\n", if (nzchar(dim_desc)) dim_desc else "(scalar)"))
  invisible(x)
}
