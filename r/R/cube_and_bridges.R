# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

.new_terrio_cube <- function(handle, path = NULL, array = "", ops = list()) {
  env <- new.env(parent = emptyenv())
  env$handle <- handle
  env$path <- path
  env$array <- as.character(array)[1L]
  env$ops <- ops
  class(env) <- "terrio_cube"
  env
}

.cube_handle <- function(x) {
  if (!inherits(x, "terrio_cube")) {
    stop("Expected a `terrio_cube` object.", call. = FALSE)
  }
  if (.tr_xptr_dead(x$handle)) {
    if (is.null(x$path) || !nzchar(x$path) || !(dir.exists(x$path) || file.exists(x$path))) {
      stop(
        "External pointer in `terrio_cube` is expired (e.g. after `readRDS()`) and backing Zarr path is unavailable.",
        call. = FALSE
      )
    }
    h <- TrCube$open_path(x$path, as.character(x$array %||% "")[1L])
    for (op in (x$ops %||% list())) {
      h <- switch(op$kind,
        select_array = h$select_array(op$array),
        slice_axis_pos = h$slice_axis_pos(op$axis0, op$start0, op$count, op$step),
        slice_dim = h$slice_dim(op$dname, op$start0, op$count, op$step),
        isel_axis_pos = h$isel_axis_pos(op$axis0, op$index0),
        isel_dim = h$isel_dim(op$dname, op$index0),
        transpose = h$transpose(op$perm0),
        h
      )
    }
    x$handle <- h
  }
  x$handle
}

#' Open and Slice Multidimensional 'Zarr' v2/v3 and 'GeoZarr' Cubes (`terrio_cube`)
#'
#' Opens a local `Zarr` v2 or v3 store (`GeoZarr`, `CF`, or `GDAL` conventions,
#' including `zstd`, `lz4`, `zlib`, `gzip`, pure-Rust `blosc`, and Zarr v3
#' sharding) as a lazy multidimensional hyperslab view (`terrio_cube`).
#'
#' @param x Path to a `.zarr` directory store.
#' @param array Optional array path inside the Zarr group hierarchy (defaults to
#'   the highest-dimensional data array).
#' @return An object of class `"terrio_cube"`.
#' @export
#' @examples
#' r <- tr_rast(array(seq_len(24), dim = c(3, 4, 2)),
#'              ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 3), crs = "EPSG:4326")
#' zdir <- tempfile(fileext = ".zarr")
#' tr_write(r, zdir, driver = "Zarr")
#' cb <- tr_cube(zdir)
#' cb
#' dim(as.array(cb))
#' unlink(zdir, recursive = TRUE)
tr_cube <- function(x, array = "") {
  if (inherits(x, "terrio_cube")) {
    if (nzchar(array)) {
      arr_nm <- as.character(array)[1L]
      new_ops <- c(x$ops %||% list(), list(list(kind = "select_array", array = arr_nm)))
      return(.new_terrio_cube(.cube_handle(x)$select_array(arr_nm), path = x$path, array = x$array %||% "", ops = new_ops))
    }
    return(x)
  }
  norm_path <- normalizePath(as.character(x)[1L], mustWork = TRUE)
  arr_nm <- as.character(array)[1L]
  h <- TrCube$open_path(norm_path, arr_nm)
  .new_terrio_cube(h, path = norm_path, array = arr_nm)
}

#' @rdname tr_cube
#' @param cube A `terrio_cube`.
#' @export
tr_arrays <- function(cube) {
  .cube_handle(cube)$array_paths()
}

#' @rdname tr_cube
#' @param dim Dimension name (character) or 1-based axis position (integer).
#' @param start 1-based starting index along `dim`.
#' @param count Number of elements to read along `dim`.
#' @param step Positive stride along `dim` (default `1L`).
#' @export
tr_slice <- function(cube, dim, start, count, step = 1L) {
  ch <- .cube_handle(cube)
  s0 <- as.integer(start)[1L] - 1L
  cnt <- as.integer(count)[1L]
  stp <- as.integer(step)[1L]
  if (is.numeric(dim)) {
    axis0 <- .resolve_cube_axis0(cube, dim)
    h_new <- ch$slice_axis_pos(axis0, s0, cnt, stp)
    op <- list(kind = "slice_axis_pos", axis0 = axis0, start0 = s0, count = cnt, step = stp)
  } else {
    dname <- .resolve_cube_dim_name(cube, dim)
    h_new <- ch$slice_dim(dname, s0, cnt, stp)
    op <- list(kind = "slice_dim", dname = dname, start0 = s0, count = cnt, step = stp)
  }
  .new_terrio_cube(h_new, path = cube$path, array = cube$array %||% "", ops = c(cube$ops %||% list(), list(op)))
}

#' @rdname tr_cube
#' @param index 1-based index along `dim` (drops the selected axis).
#' @export
tr_isel <- function(cube, dim, index) {
  ch <- .cube_handle(cube)
  idx0 <- as.integer(index)[1L] - 1L
  if (is.numeric(dim)) {
    axis0 <- .resolve_cube_axis0(cube, dim)
    h_new <- ch$isel_axis_pos(axis0, idx0)
    op <- list(kind = "isel_axis_pos", axis0 = axis0, index0 = idx0)
  } else {
    dname <- .resolve_cube_dim_name(cube, dim)
    h_new <- ch$isel_dim(dname, idx0)
    op <- list(kind = "isel_dim", dname = dname, index0 = idx0)
  }
  .new_terrio_cube(h_new, path = cube$path, array = cube$array %||% "", ops = c(cube$ops %||% list(), list(op)))
}

.resolve_cube_axis0 <- function(cube, dim) {
  nd <- length(.cube_handle(cube)$dim_names())
  idx <- as.integer(dim)[1L]
  if (is.na(idx) || idx < 1L || idx > nd) {
    stop(sprintf("Cube dimension axis %s out of range (1..%d).", as.character(dim)[1L], nd), call. = FALSE)
  }
  idx - 1L
}

.resolve_cube_dim_name <- function(cube, dim) {
  dnames <- .cube_handle(cube)$dim_names()
  d <- as.character(dim)[1L]
  if (!(d %in% dnames)) {
    stop(sprintf("Dimension '%s' not found in cube (%s).", d, paste(dnames, collapse = ", ")), call. = FALSE)
  }
  d
}

#' @export
dim.terrio_cube <- function(x) {
  .cube_handle(x)$shape()
}

#' @export
names.terrio_cube <- function(x) {
  .cube_handle(x)$dim_names()
}

#' @export
aperm.terrio_cube <- function(a, perm = NULL, ...) {
  shp <- dim(a)
  if (is.null(perm)) {
    perm0 <- rev(seq_along(shp)) - 1L
  } else if (is.character(perm)) {
    m <- match(perm, names(a))
    if (anyNA(m)) stop("Unknown dimension name in `perm`.", call. = FALSE)
    perm0 <- as.integer(m) - 1L
  } else {
    perm0 <- as.integer(perm) - 1L
  }
  h_new <- .cube_handle(a)$transpose(perm0)
  op <- list(kind = "transpose", perm0 = perm0)
  .new_terrio_cube(h_new, path = a$path, array = a$array %||% "", ops = c(a$ops %||% list(), list(op)))
}

#' @export
as.array.terrio_cube <- function(x, ...) {
  buf <- .cube_handle(x)$read_buffer()
  shp <- buf$shape
  dnames <- buf$dims
  if (!length(shp)) {
    return(buf$values)
  }
  if (length(shp) == 1L) {
    arr <- array(buf$values, dim = shp)
  } else {
    arr_rev <- array(buf$values, dim = rev(shp))
    arr <- aperm(arr_rev, rev(seq_along(shp)))
  }
  dn <- lapply(shp, function(n) NULL)
  names(dn) <- dnames
  dimnames(arr) <- dn
  arr
}

#' @export
print.terrio_cube <- function(x, ...) {
  ch <- .cube_handle(x)
  shp <- ch$shape()
  dnames <- ch$dim_names()
  dt <- ch$data_type()
  drv <- ch$driver_name()
  act <- ch$active_array()
  all_arr <- ch$array_paths()

  cat(sprintf("<terrio_cube> [%s | array: %s | %s]\n", drv, act, dt))
  dim_desc <- paste(sprintf("%s=%d", dnames, shp), collapse = " x ")
  cat(sprintf("  shape  : %s\n", if (nzchar(dim_desc)) dim_desc else "(scalar)"))
  if (length(all_arr) > 1L) {
    cat(sprintf("  arrays : %s\n", paste(all_arr, collapse = ", ")))
  }
  invisible(x)
}

#' Stream a Remote 2D/3D 'Zarr' / 'GeoZarr' Raster Store via Zero-TLS `SparseObjects`
#'
#' Opens a remote HTTP/S3 Zarr v2/v3 or GeoZarr raster store lazily by driving
#' `terrio::sparse::SparseObjects` through R's `curl` (or a custom object
#' callback `fetch_obj_fn(key, kind, offset, length)`).
#'
#' @param url Base URL of the `.zarr` store (or virtual store identifier when
#'   `fetch_obj_fn` is provided).
#' @param key Optional sub-array path inside the Zarr group hierarchy (`""` for
#'   root/auto-detected array).
#' @param fetch_obj_fn Optional custom callback `function(key, kind, offset, length)`
#'   returning `raw` bytes or `NULL` (when an optional metadata object such as
#'   `.zarray` vs `zarr.json` does not exist).
#' @param headers Optional named character vector of HTTP headers.
#' @return A window-streamable `terrio_rast`.
#' @export
#' @examples
#' r <- tr_rast(matrix(as.double(1:16), 4, 4), ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:4326")
#' zdir <- tempfile(fileext = ".zarr")
#' tr_write(r, zdir, driver = "Zarr")
#' mock_fetch <- function(key, kind, off, len) {
#'   p <- file.path(zdir, key)
#'   if (!file.exists(p) || dir.exists(p)) return(NULL)
#'   bytes <- readBin(p, "raw", n = file.info(p)$size)
#'   if (identical(kind, "at")) {
#'     s1 <- floor(off) + 1
#'     if (s1 > length(bytes)) return(raw(0))
#'     return(bytes[seq.int(s1, min(length(bytes), floor(off + len)))])
#'   }
#'   bytes
#' }
#' rz <- tr_rast_zarr_remote("https://example.invalid/demo.zarr", fetch_obj_fn = mock_fetch)
#' dim(rz)
#' unlink(zdir, recursive = TRUE)
tr_rast_zarr_remote <- function(url, key = "", fetch_obj_fn = NULL, headers = NULL) {
  clean_u <- .tr_clean_url(as.character(url)[1L])
  cb <- if (!is.null(fetch_obj_fn)) {
    fetch_obj_fn
  } else {
    function(k, kind, off, len) .tr_default_fetch_zarr_object(clean_u, k, kind, off, len, headers = headers)
  }
  objs <- TrSparseObjects$new()
  h <- .tr_sparse_objects_drive(objs, cb, function() {
    TrRast$from_zarr_objects(objs, basename(clean_u), as.character(key)[1L])
  })
  .new_terrio_rast(h, path = clean_u, sparse_objs = objs, fetch_obj_fn = cb)
}

.tiles_handle <- function(x) {
  if (!inherits(x, "terrio_tiles")) {
    stop("Expected a `terrio_tiles` object.", call. = FALSE)
  }
  if (.tr_xptr_dead(x$handle)) {
    if (!is.null(x$raw) && is.raw(x$raw)) {
      x$handle <- TrTiles$from_bytes(x$raw)
    } else if (!is.null(x$path) && nzchar(x$path) && file.exists(x$path)) {
      x$handle <- TrTiles$open_path(x$path)
    } else {
      stop(
        "External pointer in `terrio_tiles` is expired (e.g. after `readRDS()`). ",
        "Reopen the remote archive with `tr_tiles()`.",
        call. = FALSE
      )
    }
  }
  x$handle
}

#' Open and Query 'PMTiles' v3 and 'MBTiles' Tile Archives (`terrio_tiles`)
#'
#' Opens a local, in-memory `raw`, or remote `http(s)://*.pmtiles` archive (via
#' zero-TLS `SparseFile` HTTP Range requests) and extracts raw XYZ vector/raster
#' tile payloads.
#'
#' @param x File path, `raw` byte vector, or remote `.pmtiles` URL.
#' @param fetch_fn,file_size,headers Optional custom range callback, byte size,
#'   and HTTP headers for remote `PMTiles` archives.
#' @return `tr_tiles()` returns an object of class `"terrio_tiles"`; `tr_tile()`
#'   returns a `raw` vector (or `NULL` when the tile is absent).
#' @export
#' @examples
#' r <- tr_rast(matrix(as.numeric(1:64), 8, 8),
#'              ext = c(xmin = -1, ymin = -1, xmax = 1, ymax = 1), crs = "EPSG:4326", data_type = "uint8")
#' tf <- tempfile(fileext = ".pmtiles")
#' tr_write(r, tf, driver = "PMTiles")
#' arch <- tr_tiles(tf)
#' arch
#' unlink(tf)
tr_tiles <- function(x, fetch_fn = NULL, file_size = NULL, headers = NULL) {
  env <- new.env(parent = emptyenv())
  class(env) <- "terrio_tiles"
  if (is.raw(x)) {
    env$raw <- x
    env$handle <- TrTiles$from_bytes(x)
    return(env)
  }
  src <- as.character(x)[1L]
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
    env$url <- url
    env$sparse <- sp
    env$fetch_fn <- cb
    env$handle <- .tr_sparse_drive(sp, cb, function() TrTiles$from_sparse(sp))
    return(env)
  }
  norm_p <- normalizePath(src, mustWork = TRUE)
  env$path <- norm_p
  env$handle <- TrTiles$open_path(norm_p)
  env
}

#' @rdname tr_tiles
#' @param tiles A `terrio_tiles` archive.
#' @param z,x_tile,y_tile Integer XYZ tile coordinates.
#' @export
tr_tile <- function(tiles, z, x_tile, y_tile) {
  th <- .tiles_handle(tiles)
  op <- function() th$tile(as.integer(z)[1L], as.integer(x_tile)[1L], as.integer(y_tile)[1L])
  if (!is.null(tiles$sparse) && !is.null(tiles$fetch_fn) && !.tr_xptr_dead(tiles$sparse)) {
    .tr_sparse_drive(tiles$sparse, tiles$fetch_fn, op)
  } else {
    op()
  }
}

#' @export
print.terrio_tiles <- function(x, ...) {
  inf <- .tiles_handle(x)$info()
  cat(sprintf(
    "<terrio_tiles> [%s | format: %s | %s]\n",
    inf$driver,
    inf$format,
    if (isTRUE(inf$is_vector)) "vector MVT" else "raster tiles"
  ))
  cat(sprintf("  zoom range : %d .. %d\n", inf$zoom_range[1L], inf$zoom_range[2L]))
  if (!anyNA(inf$extent)) {
    cat(sprintf(
      "  bounds     : %.6g, %.6g, %.6g, %.6g  (xmin, xmax, ymin, ymax)\n",
      inf$extent[1L], inf$extent[2L], inf$extent[3L], inf$extent[4L]
    ))
  }
  invisible(x)
}

# ── Seamless `terra`, `sf`, and `wk` Interoperability Bridges ────────────────

#' Convert Between 'terrio' and 'terra' / 'sf' / 'wk' Objects
#'
#' `as_terra()` is an S3 generic converting a `terrio_rast` into a
#' `terra::SpatRaster` (using zero-copy file handoff when disk-backed, while
#' preserving in-session CRS and band-name overrides) and a `terrio_vect` into a
#' `terra::SpatVector`. `as_sf()` is an S3 generic converting a `terrio_vect`
#' into an `sf::sf` data frame via WKB. `as_terrio()` converts `SpatRaster`,
#' `SpatVector`, `sf`, `sfc`, `wk_wkb`, matrices, arrays, or file paths into
#' `terrio_rast` / `terrio_vect`.
#'
#' @param x Object to convert.
#' @param ... Additional arguments passed to methods.
#' @return
#' - `as_terra()`: A `terra::SpatRaster` or `terra::SpatVector`.
#' - `as_sf()`: An `sf::sf` object.
#' - `as_terrio()`: A `terrio_rast` or `terrio_vect`.
#' @export
#' @examples
#' r <- tr_rast(matrix(1:12, 3, 4, byrow = TRUE),
#'              ext = c(xmin = -100, ymin = 18, xmax = -96, ymax = 21), crs = "EPSG:4326")
#' if (requireNamespace("terra", quietly = TRUE)) {
#'   sr <- as_terra(r)
#'   r_back <- as_terrio(sr)
#'   dim(r_back)
#' }
as_terra <- function(x, ...) {
  UseMethod("as_terra")
}

#' @export
as_terra.terrio_rast <- function(x, ...) {
  if (!requireNamespace("terra", quietly = TRUE)) {
    stop("Package 'terra' is required for `as_terra()`.", call. = FALSE)
  }
  # Fast zero-copy file handoff when backed by an existing local raster file
  if (!is.null(x$path) && !(.tr_is_url(x$path)) && is.null(x$raw) && file.exists(x$path)) {
    sr_try <- tryCatch(terra::rast(x$path), error = function(e) NULL)
    if (!is.null(sr_try)) {
      if (!is.null(x$crs_override)) {
        terra::crs(sr_try) <- tr_crs(x)$wkt
      }
      if (!is.null(x$names_override)) {
        names(sr_try) <- names(x)
      }
      return(sr_try)
    }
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
  terra::values(sr) <- tr_values(x, mat = TRUE)
  names(sr) <- names(x)
  sr
}

#' @export
as_terra.terrio_vect <- function(x, ...) {
  if (!requireNamespace("terra", quietly = TRUE)) {
    stop("Package 'terra' is required for `as_terra()`.", call. = FALSE)
  }
  wkt <- tr_wkt(x)
  attrs <- as.data.frame(x, geom = "none")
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
  wkb <- structure(tr_wkb(x), class = "WKB")
  crs_info <- tr_crs(x)
  crs_arg <- if (!isTRUE(crs_info$is_empty) && nzchar(crs_info$wkt)) {
    sf::st_crs(crs_info$wkt)
  } else {
    sf::NA_crs_
  }
  sfc <- sf::st_as_sfc(wkb, crs = crs_arg)
  attrs <- as.data.frame(x, geom = "none")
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
  if (!terra::inMemory(x) && !any(terra::window(x))) {
    src_df <- terra::sources(x, bands = TRUE)
    unique_files <- unique(src_df$source)
    if (length(unique_files) == 1L && nzchar(unique_files[1L]) && file.exists(unique_files[1L])) {
      r_full <- tr_rast(unique_files[1L], ...)
      if (identical(as.integer(src_df$bands), seq_len(dim(r_full)[3L])) &&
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
          tr_crs(r_full) <- in_crs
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

#' @export
as_terrio.SpatVector <- function(x, ...) {
  if (!requireNamespace("terra", quietly = TRUE)) {
    stop("Package 'terra' is required.", call. = FALSE)
  }
  wkb_list <- terra::geom(x, wkb = TRUE)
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
as_terrio.wk_wkb <- function(x, crs = "", ...) {
  crs_obj <- attr(x, "crs")
  crs_str <- if (nzchar(crs)) {
    as.character(crs)[1L]
  } else if (is.character(crs_obj) && length(crs_obj) == 1L && !is.na(crs_obj)) {
    crs_obj
  } else {
    ""
  }
  wkb_clean <- if (requireNamespace("wk", quietly = TRUE)) {
    # Re-encode to ISO WKB (strips any embedded 4-byte EWKB SRID payload)
    wk::wkb_translate_wkb(x)
  } else {
    unclass(x)
  }
  .vect_from_wkb_and_df(wkb_clean, data.frame(row.names = seq_along(wkb_clean)), crs = crs_str, layer_name = "wkb")
}

#' @export
as_terrio.matrix <- function(x, ...) {
  tr_rast(x, ...)
}

#' @export
as_terrio.array <- function(x, ...) {
  tr_rast(x, ...)
}

#' @export
as_terrio.character <- function(x, ...) {
  p <- x[1L]
  if (file.exists(p)) {
    inf <- tryCatch(tr_info(p), error = function(e) NULL)
    if (!is.null(inf) && !is.null(inf$layers)) {
      return(tr_vect(p, ...))
    }
  }
  tr_rast(p, ...)
}
