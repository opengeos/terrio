# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

.mdim_local_source_path <- function(path) {
  if (is.null(path) || !nzchar(path)) {
    return(NULL)
  }
  resolved <- tr_mdim_local_source_path_impl(path)
  if (is.na(resolved) || !nzchar(resolved)) {
    return(NULL)
  }
  normalizePath(resolved, mustWork = TRUE)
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
      label <- if (!is.null(x$path)) x$path else check_path
      stop(
        sprintf("The dataset source '%s' changed on disk since `tr_multidim()` opened it; reopen with `tr_multidim()`.", label),
        call. = FALSE
      )
    }
  }
  if (!is.null(x$sources)) {
    for (src in x$sources) {
      .check_mdim_fresh(src)
    }
  }
}

.new_terrio_mdim <- function(
    handle,
    path = NULL,
    raw = NULL,
    zarr_store = NULL,
    source_path = NULL,
    source_stamp = NULL,
    sources = NULL) {
  env <- new.env(parent = emptyenv())
  env$handle <- handle
  env$path <- path
  env$raw <- raw
  env$zarr_store <- zarr_store
  env$source_path <- source_path
  env$source_stamp <- source_stamp
  env$sources <- sources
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
        stop(sprintf("Can't reopen this dataset's source '%s' after `readRDS()`: %s", .redact_url_query(x$path), conditionMessage(e)), call. = FALSE)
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
#' preserve packed source values, passing `_FillValue` sentinels through
#' rather than converting them to `NA` (subject to the same `Int32` promotion
#' for `-2147483648` and `Int64`/`UInt64` `double`-conversion rounding outside
#' `[-2^53, 2^53]`, which warns on precision loss).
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
    .mdim_handle(x)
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
    if (startsWith(x, "~")) {
      x <- path.expand(x)
    }
    is_local <- file.exists(x) || dir.exists(x)
    norm_path <- if (is_local) normalizePath(x, mustWork = TRUE) else x
    src_path <- .mdim_local_source_path(norm_path)
    src_stamp <- .mdim_source_stamp(src_path)
    h <- TrMdim$open_path(norm_path)
    reopen_path <- if (is_local) {
      norm_path
    } else {
      resolved_reopen <- tr_mdim_reopen_path_impl(norm_path)
      if (is.na(resolved_reopen) || !nzchar(resolved_reopen)) NULL else resolved_reopen
    }
    .new_terrio_mdim(h, path = reopen_path, source_path = src_path, source_stamp = src_stamp)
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

.is_zarr_json_object_raw <- function(b) {
  if (!is.raw(b) || !length(b) || any(b == as.raw(0x00))) {
    return(FALSE)
  }
  if (length(b) >= 3L && identical(b[1:3], as.raw(c(0xef, 0xbb, 0xbf)))) {
    b <- b[-(1:3)]
  }
  ws <- as.raw(c(0x20, 0x09, 0x0a, 0x0d))
  non_ws <- which(!(b %in% ws))
  if (length(non_ws) < 2L ||
      b[non_ws[1L]] != as.raw(0x7b) ||
      b[non_ws[length(non_ws)]] != as.raw(0x7d)) {
    return(FALSE)
  }
  validUTF8(rawToChar(b))
}

.is_zarr_store_list <- function(x) {
  nms <- names(x)
  if (!is.list(x) || is.data.frame(x) || !length(x) ||
      is.null(nms) || any(is.na(nms) | !nzchar(nms)) ||
      !all(vapply(x, is.raw, logical(1L)))) {
    return(FALSE)
  }
  cand_idx <- which(sub("^.*/", "", nms) %in% c(".zgroup", ".zarray", ".zmetadata", "zarr.json"))
  length(cand_idx) > 0L && any(vapply(x[cand_idx], .is_zarr_json_object_raw, logical(1L)))
}

#' Mosaic Coordinate-Aligned Multidimensional Datasets
#'
#' Builds a lazy, coordinate-aligned mosaic of numeric arrays across two or
#' more (or one wrapped in `list()`) multidimensional datasets
#' (`terrio::multidim::mosaic`, matching `terrio mdmosaic`, GDAL 3.13.3
#' `gdal mdim mosaic`, and Python's `terrio.mosaic_multidim()`).
#'
#' @details
#' For overlapping coordinates, the last dataset in `x` wins. When `dst` is
#' `NULL`, reading a view (`as.array()`, [tr_isel()], [tr_slice()]) fetches only
#' intersecting source hyperslabs. Lazy mosaics reference live sources: staged or
#' metadata-changing replacements invalidate the mosaic and its existing views,
#' whereas external in-place chunk edits with unchanged metadata may be visible;
#' write a snapshot via `dst` or [tr_write()] for an independent copy. When `dst`
#' is given, a numeric NetCDF-4 (`.nc`) or Zarr v2 (`.zarr`) snapshot is written
#' to `dst` (staged beside `dst` when `overwrite = TRUE` replaces an existing
#' target) and returned opened lazily via [tr_multidim()].
#'
#' @param x A `list` of multidimensional inputs (`terrio_mdim`, file/Zarr paths
#'   or URLs, `raw` NetCDF/HDF5 vectors, or named `list` Zarr stores), or a
#'   character vector of 2 or more paths/URLs. Wrap a single input in `list()`.
#' @param dst Optional local output `.nc` (NetCDF-4) file or `.zarr` (Zarr v2)
#'   store path to write a numeric snapshot to.
#' @param arrays Optional character vector of array paths or unambiguous local
#'   names to mosaic. Defaults to `NULL` (all arrays with at least two
#'   dimensions, plus their dimension indexing variables).
#' @param overwrite Logical; when `FALSE` (default), refuse to replace an
#'   existing file or Zarr store at `dst`. Existing non-Zarr directories are
#'   never deleted even when `overwrite = TRUE`.
#' @return A lazy `terrio_mdim` dataset: in-process over `x` when `dst` is
#'   `NULL`, or opened lazily from `dst` (and reopenable across
#'   `saveRDS()`/`readRDS()`) when `dst` is given.
#' @export
#' @examples
#' d1 <- tempfile()
#' d2 <- tempfile()
#' dir.create(d1)
#' dir.create(d2)
#' z1 <- file.path(d1, "tile.zarr")
#' z2 <- file.path(d2, "tile.zarr")
#' r1 <- tr_raster(matrix(1:4, 2, 2), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:4326")
#' r2 <- tr_raster(matrix(5:8, 2, 2), ext = c(xmin = 2, ymin = 0, xmax = 4, ymax = 2), crs = "EPSG:4326")
#' tr_write(r1, z1, driver = "Zarr")
#' tr_write(r2, z2, driver = "Zarr")
#' m <- tr_mosaic_multidim(c(z1, z2))
#' dim(m[["/tile"]])
#' unlink(c(d1, d2), recursive = TRUE)
tr_mosaic_multidim <- function(
    x,
    dst = NULL,
    arrays = NULL,
    overwrite = FALSE) {
  overwrite <- .scalar_lgl(overwrite, "overwrite")
  if (!is.null(dst)) {
    if (!is.character(dst) || length(dst) != 1L || is.na(dst) || !nzchar(trimws(dst))) {
      stop("`dst` must be a single non-missing, non-empty file path or `NULL`.", call. = FALSE)
    }
    if (startsWith(dst, "~")) {
      dst <- path.expand(dst)
    }
    trimmed_dst <- if (.Platform$OS.type == "windows") sub("[/\\\\]+$", "", dst) else sub("/+$", "", dst)
    if (nzchar(trimmed_dst)) {
      dst <- trimmed_dst
    }
    tr_mdim_preflight_dst_impl(dst)
    if (dir.exists(dst)) {
      if (!overwrite) {
        stop(sprintf("Output directory '%s' already exists and `overwrite = FALSE`.", dst), call. = FALSE)
      }
      zarr_markers <- file.path(dst, c("zarr.json", ".zgroup", ".zarray"))
      if (!any(file.exists(zarr_markers))) {
        stop(
          sprintf("Refusing to delete existing non-Zarr directory '%s'; remove it manually or specify a `.zarr` target.", dst),
          call. = FALSE
        )
      }
    } else if (file.exists(dst) && !overwrite) {
      stop(sprintf("Output file '%s' already exists and `overwrite = FALSE`.", dst), call. = FALSE)
    }
  }
  if (!is.null(arrays)) {
    if (!is.character(arrays) || !length(arrays) || anyNA(arrays) || any(!nzchar(trimws(arrays)))) {
      stop("`arrays` must be `NULL` or a non-empty character vector of array names or paths.", call. = FALSE)
    }
  }
  if (inherits(x, c("terrio_mdim", "terrio_mdim_array")) ||
      is.raw(x) ||
      is.data.frame(x) ||
      .is_zarr_store_list(x) ||
      (is.character(x) && length(x) == 1L)) {
    stop(
      "`x` must be a `list` of multidimensional inputs or a character vector of 2 or more paths; wrap a single input in `list()`.",
      call. = FALSE
    )
  }
  items <- if (is.character(x)) {
    if (!length(x)) {
      stop("`x` must contain at least one multidimensional input.", call. = FALSE)
    }
    if (anyNA(x) || any(!nzchar(trimws(x)))) {
      stop("`x` must contain non-empty multidimensional paths or URLs.", call. = FALSE)
    }
    as.list(x)
  } else if (is.list(x)) {
    if (!length(x)) {
      stop("`x` must contain at least one multidimensional input.", call. = FALSE)
    }
    for (el in x) {
      if (inherits(el, "terrio_mdim_array")) {
        stop(
          "`x` elements must be multidimensional datasets, not `terrio_mdim_array` views; pass the dataset and select arrays with `arrays`.",
          call. = FALSE
        )
      }
      if (is.null(el) || (is.character(el) && (length(el) != 1L || is.na(el) || !nzchar(trimws(el))))) {
        stop("`x` elements must be non-empty paths/URLs or multidimensional dataset inputs.", call. = FALSE)
      }
    }
    x
  } else {
    stop(
      "`x` must be a `list` of multidimensional inputs or a character vector of 2 or more paths; wrap a single input in `list()`.",
      call. = FALSE
    )
  }

  # Clear any warnings left queued by earlier operations so `on.exit` scopes
  # emitted warnings strictly to opening and mosaicking this call's sources.
  invisible(tr_take_warnings_impl())
  on.exit({
    for (w in tr_take_warnings_impl()) {
      warning(w, call. = FALSE)
    }
  }, add = TRUE)

  plan <- TrMdimMosaicPlan$new()
  opened_sources <- vector("list", length(items))
  for (i in seq_along(items)) {
    el <- items[[i]]
    if (is.character(el) && startsWith(el, "~")) {
      el <- path.expand(el)
    }
    ds <- if (inherits(el, "terrio_mdim")) el else tr_multidim(el)
    plan$add(.mdim_handle(ds))
    opened_sources[[i]] <- ds
  }
  arr_vec <- if (is.null(arrays)) character() else as.character(arrays)
  h <- plan$run(arr_vec)
  if (!is.null(dst)) {
    tmp_mdim <- .new_terrio_mdim(h, sources = opened_sources)
    .write_staged(tmp_mdim, dst, overwrite, function(write_target) {
      .check_mdim_fresh(tmp_mdim)
      h$write_path(write_target)
    })
    return(tr_multidim(dst))
  }
  .new_terrio_mdim(h, sources = opened_sources)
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
    resize <- .scalar_lgl(dots$resize, "resize")
    if (!resize) {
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
