# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

.new_terrio_vect <- function(
    handle,
    path = NULL,
    raw = NULL,
    raw_name = "memory.fgb",
    open_layer = "",
    active_layer = "",
    filter_bbox = numeric(),
    skip = 0L,
    max_features = -1L,
    crs_override = NULL) {
  env <- new.env(parent = emptyenv())
  env$handle <- handle
  env$path <- path
  env$raw <- raw
  env$raw_name <- raw_name
  env$open_layer <- open_layer
  env$active_layer <- active_layer
  env$filter_bbox <- filter_bbox
  env$skip <- as.integer(skip)[1L]
  env$max_features <- as.integer(max_features)[1L]
  env$crs_override <- crs_override
  class(env) <- "terrio_vect"
  env
}

.clone_terrio_vect_meta <- function(x, handle, active_layer = x$active_layer %||% "", crs_override = x$crs_override) {
  .new_terrio_vect(
    handle,
    path = x$path,
    raw = x$raw,
    raw_name = x$raw_name %||% "memory.fgb",
    open_layer = x$open_layer %||% "",
    active_layer = active_layer,
    filter_bbox = x$filter_bbox %||% numeric(),
    skip = x$skip %||% 0L,
    max_features = x$max_features %||% -1L,
    crs_override = crs_override
  )
}

.vect_handle <- function(x) {
  if (!inherits(x, "terrio_vect")) {
    stop("Expected a `terrio_vect` object.", call. = FALSE)
  }
  if (.tr_xptr_dead(x$handle)) {
    olyr <- as.character(x$open_layer %||% "")[1L]
    alyr <- as.character(x$active_layer %||% "")[1L]
    bb <- as.double(x$filter_bbox %||% numeric())
    sk <- as.integer(x$skip %||% 0L)[1L]
    mf <- as.integer(x$max_features %||% -1L)[1L]
    if (!is.null(x$raw) && is.raw(x$raw)) {
      h <- TrVect$open_bytes(x$raw, x$raw_name %||% "rehydrated.fgb", olyr, bb, sk, mf)
    } else if (!is.null(x$path) && nzchar(x$path) && file.exists(x$path)) {
      h <- TrVect$open_path(x$path, olyr, bb, sk, mf)
    } else {
      stop(
        "External pointer in `terrio_vect` is expired (e.g. after `readRDS()`). ",
        "Call `tr_pack(v)` before `saveRDS(v, ...)` for in-memory vectors.",
        call. = FALSE
      )
    }
    if (nzchar(alyr) && !identical(alyr, h$active_layer_name())) {
      h <- h$with_active_layer(alyr)
    }
    if (!is.null(x$crs_override)) {
      h <- h$with_crs(as.character(x$crs_override)[1L])
    }
    x$handle <- h
  }
  x$handle
}

`%||%` <- function(a, b) if (is.null(a)) b else a

#' Open or Construct a 'terrio' Vector Layer (`terrio_vect`)
#'
#' Opens vector datasets (`FlatGeobuf`, `GeoPackage`, `GeoJSON`, `GeoJSONSeq`,
#' `TopoJSON`, `Shapefile`, `KML`/`KMZ`, `GML`, `GPX`, `CSV`, `MapInfo`,
#' `CityJSON`, `PMTiles`, `MBTiles`), streams Hilbert-indexed remote
#' `http(s)://*.fgb` files via zero-TLS `SparseFile` byte-range requests, parses
#' WKT/GeoJSON strings, or converts `sf`, `SpatVector`, `wk_wkb`, and
#' coordinate `data.frame` objects.
#'
#' @param x A file path, remote `.fgb` URL, WKT/GeoJSON text string, `raw` byte
#'   vector, `data.frame` / `matrix` of `(x, y)` coordinates, `sf`/`sfc`,
#'   `SpatVector`, or `wk_wkb`.
#' @param layer Optional layer name for multi-layer containers (`GeoPackage`,
#'   `KML`, `PMTiles`).
#' @param ext Optional spatial filter extent — numeric `c(xmin, xmax, ymin, ymax)`,
#'   `terrio_ext`, `SpatExtent`, or an `sf` `bbox`.
#' @param crs Coordinate reference system string when constructing from text,
#'   WKB, or coordinates.
#' @param skip Number of initial features to skip (`0L` default).
#' @param max_features Maximum number of features to read (`-1L` for all).
#' @param geom_cols Character vector of length 2 naming coordinate columns when
#'   `x` is a point `data.frame` (defaults to auto-detecting `x`/`y` or
#'   `lon`/`lat`).
#' @param attrs Optional `data.frame` of feature attributes when `x` is a
#'   character vector of WKT geometries.
#' @param name Virtual filename hint when `x` is a `raw` vector.
#' @param fetch_fn,file_size,headers Optional custom HTTP Range callback, byte
#'   size, and headers for remote FlatGeobuf URLs.
#' @return An object of class `"terrio_vect"`.
#' @export
#' @examples
#' poly <- tr_vect("POLYGON ((-100 18, -98 18, -98 20, -100 20, -100 18))", crs = "EPSG:4326")
#' poly
#' tr_ext(poly)
tr_vect <- function(
    x,
    layer = "",
    ext = NULL,
    crs = "",
    skip = 0L,
    max_features = -1L,
    geom_cols = NULL,
    attrs = NULL,
    name = "memory.geojson",
    fetch_fn = NULL,
    file_size = NULL,
    headers = NULL) {
  if (inherits(x, "terrio_vect")) {
    if (nzchar(layer)) {
      lyr_nm <- as.character(layer)[1L]
      return(.clone_terrio_vect_meta(x, .vect_handle(x)$with_active_layer(lyr_nm), active_layer = lyr_nm))
    }
    return(x)
  }
  if (inherits(x, c("sf", "sfc", "SpatVector", "wk_wkb"))) {
    return(as_terrio(x, crs = crs))
  }
  bbox_vec <- .normalize_filter_ext(ext)

  if (is.raw(x)) {
    nm_str <- as.character(name)[1L]
    lyr_str <- as.character(layer)[1L]
    sk_int <- as.integer(skip)[1L]
    mf_int <- as.integer(max_features)[1L]
    h <- TrVect$open_bytes(x, nm_str, lyr_str, bbox_vec, sk_int, mf_int)
    return(.new_terrio_vect(
      h,
      raw = x,
      raw_name = nm_str,
      open_layer = lyr_str,
      active_layer = h$active_layer_name(),
      filter_bbox = bbox_vec,
      skip = sk_int,
      max_features = mf_int
    ))
  }
  if (is.matrix(x) && is.numeric(x) && ncol(x) >= 2L) {
    df <- as.data.frame(x)
    if (is.null(colnames(x))) colnames(df)[1:2] <- c("x", "y")
    return(.vect_from_point_df(df, geom_cols = colnames(df)[1:2], crs = crs))
  }
  if (is.data.frame(x)) {
    return(.vect_from_point_df(x, geom_cols = geom_cols, crs = crs))
  }
  if (is.character(x) && length(x) >= 1L) {
    if (length(x) > 1L || !is.null(attrs)) {
      attr_df <- if (is.null(attrs)) data.frame() else as.data.frame(attrs, stringsAsFactors = FALSE)
      if (ncol(attr_df) > 0L && nrow(attr_df) != length(x)) {
        stop("`nrow(attrs)` must match `length(x)` when constructing WKT features.", call. = FALSE)
      }
      wkb_list <- lapply(x, function(s) {
        if (is.na(s) || !nzchar(trimws(s))) return(raw(0))
        tmp <- TrVect$from_text(s, "wkt", "")
        tmp$wkb_list()[[1L]]
      })
      return(.vect_from_wkb_and_df(wkb_list, attr_df, crs = crs, layer_name = if (nzchar(layer)) layer else "layer"))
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
      h <- .tr_sparse_drive(sp, cb, function() {
        TrVect$from_flatgeobuf_sparse(sp, basename(url), bbox_vec)
      })
      return(.new_terrio_vect(h, path = url))
    }
    trimmed <- trimws(src)
    is_inline_geom <- !file.exists(src) && (
      grepl("^\\{", trimmed) ||
        grepl("^(SRID=[0-9]+;)?\\s*(POINT|LINESTRING|POLYGON|MULTIPOINT|MULTILINESTRING|MULTIPOLYGON|GEOMETRYCOLLECTION)\\b", trimmed, ignore.case = TRUE)
    )
    if (is_inline_geom) {
      lname <- if (nzchar(layer)) layer else "geometry"
      h <- TrVect$from_text(trimmed, lname, as.character(crs)[1L])
      return(.new_terrio_vect(h))
    }
    norm_path <- normalizePath(src, mustWork = TRUE)
    lyr_str <- as.character(layer)[1L]
    sk_int <- as.integer(skip)[1L]
    mf_int <- as.integer(max_features)[1L]
    h <- TrVect$open_path(
      norm_path,
      lyr_str,
      bbox_vec,
      sk_int,
      mf_int
    )
    return(.new_terrio_vect(
      h,
      path = norm_path,
      open_layer = lyr_str,
      active_layer = h$active_layer_name(),
      filter_bbox = bbox_vec,
      skip = sk_int,
      max_features = mf_int
    ))
  }
  stop(sprintf("Cannot construct `terrio_vect` from object of class '%s'.", class(x)[1L]), call. = FALSE)
}

# Normalize an extent (`c(xmin, xmax, ymin, ymax)`, `terrio_ext`, `SpatExtent`, or named `sf` `bbox`)
# into Rust `VectorOpenOptions::spatial_filter` order `(min_x, min_y, max_x, max_y)`.
.normalize_filter_ext <- function(ext) {
  if (is.null(ext)) {
    return(numeric())
  }
  if (inherits(ext, "SpatExtent")) {
    v <- as.double(as.vector(ext))
    return(c(v[1L], v[3L], v[2L], v[4L]))
  }
  if (inherits(ext, "terrio_ext")) {
    b <- as.double(ext)
    return(c(b[1L], b[3L], b[2L], b[4L]))
  }
  nms <- names(ext)
  if (inherits(ext, "bbox") || (!is.null(nms) && all(c("xmin", "xmax", "ymin", "ymax") %in% nms))) {
    b <- as.double(c(ext[["xmin"]], ext[["ymin"]], ext[["xmax"]], ext[["ymax"]]))
    if (length(b) != 4L || anyNA(b)) {
      stop("`ext` must be length-4 numeric `c(xmin, xmax, ymin, ymax)` without `NA`.", call. = FALSE)
    }
    return(b)
  }
  b <- as.double(ext)
  if (length(b) != 4L || anyNA(b)) {
    stop("`ext` must be length-4 numeric `c(xmin, xmax, ymin, ymax)` or a `terrio_ext` object.", call. = FALSE)
  }
  c(b[1L], b[3L], b[2L], b[4L])
}

.vect_from_point_df <- function(df, geom_cols = NULL, crs = "") {
  cn <- colnames(df)
  if (is.null(geom_cols)) {
    x_hit <- match(tolower(cn), c("x", "lon", "lng", "longitude", "easting"))
    y_hit <- match(tolower(cn), c("y", "lat", "latitude", "northing"))
    xi <- which(!is.na(x_hit))[1L]
    yi <- which(!is.na(y_hit))[1L]
    if (is.na(xi) || is.na(yi)) {
      stop("Could not infer coordinate columns in `data.frame`; specify `geom_cols = c('x', 'y')`.", call. = FALSE)
    }
    geom_cols <- cn[c(xi, yi)]
  }
  xs <- as.double(df[[geom_cols[1L]]])
  ys <- as.double(df[[geom_cols[2L]]])
  wkb_list <- Map(.encode_point_wkb_le, xs, ys)
  attr_df <- df[, setdiff(cn, geom_cols), drop = FALSE]
  .vect_from_wkb_and_df(wkb_list, attr_df, crs = crs, layer_name = "points")
}

# Fast pure-R IEEE-754 little-endian 2D Point WKB encoder (21 bytes: 0x01 + uint32(1) + f64(x) + f64(y))
.encode_point_wkb_le <- function(x, y) {
  if (is.na(x) || is.na(y)) {
    return(raw(0))
  }
  con <- rawConnection(raw(0), "wb")
  on.exit(close(con))
  writeBin(as.raw(1L), con, endian = "little")
  writeBin(1L, con, size = 4L, endian = "little")
  writeBin(c(as.double(x), as.double(y)), con, size = 8L, endian = "little")
  rawConnectionValue(con)
}

.vect_from_wkb_and_df <- function(wkb_list, attr_df, crs = "", layer_name = "layer") {
  n_cols <- ncol(attr_df)
  col_names <- if (n_cols > 0L) as.character(colnames(attr_df)) else character()
  col_types <- character(n_cols)
  cols_list <- vector("list", n_cols)

  for (j in seq_len(n_cols)) {
    col <- attr_df[[j]]
    if (is.factor(col)) col <- as.character(col)
    if (inherits(col, c("Date", "POSIXt"))) col <- format(col)
    if (is.integer(col)) {
      col_types[j] <- "integer"
      cols_list[[j]] <- col
    } else if (is.numeric(col)) {
      col_types[j] <- "double"
      cols_list[[j]] <- as.double(col)
    } else if (is.logical(col)) {
      col_types[j] <- "logical"
      cols_list[[j]] <- col
    } else {
      col_types[j] <- "character"
      cols_list[[j]] <- as.character(col)
    }
  }
  wkb_clean <- lapply(wkb_list, function(el) if (is.null(el)) raw(0) else as.raw(el))
  h <- TrVect$from_wkb(
    wkb_clean,
    col_names,
    col_types,
    cols_list,
    as.character(crs)[1L],
    as.character(layer_name)[1L]
  )
  .new_terrio_vect(h)
}

#' Inspect Vector Layers and Export WKB / WKT Geometries
#'
#' `tr_layers()` lists layer names inside a vector file or `terrio_vect`.
#' `tr_wkb()` returns a list of ISO little-endian WKB `raw` vectors, and
#' `tr_wkt()` returns a `character` vector of WKT strings.
#'
#' @param x A `terrio_vect` (or file path for `tr_layers()`).
#' @return Character vector (`tr_layers()`, `tr_wkt()`) or a plain `list` of
#'   `raw` ISO WKB vectors (`tr_wkb()`, regardless of whether `wk` is installed;
#'   use `wk::as_wkb(x)` for a `"wk_wkb"` vector).
#' @export
#' @examples
#' v <- tr_vect("POINT (-99.13 19.43)", crs = "EPSG:4326")
#' tr_wkt(v)
#' length(tr_wkb(v)[[1]])
tr_layers <- function(x) {
  if (inherits(x, "terrio_vect")) {
    return(.vect_handle(x)$layer_names())
  }
  if (is.character(x) && length(x) == 1L) {
    return(tr_list_layers_impl(normalizePath(x, mustWork = TRUE)))
  }
  stop("`tr_layers()` expects a file path or `terrio_vect`.", call. = FALSE)
}

#' @rdname tr_layers
#' @export
tr_active_layer <- function(x) {
  .vect_handle(x)$active_layer_name()
}

#' @rdname tr_layers
#' @param value Name of the layer to activate (returns a new `terrio_vect`).
#' @export
`tr_active_layer<-` <- function(x, value) {
  lyr_nm <- as.character(value)[1L]
  .clone_terrio_vect_meta(x, .vect_handle(x)$with_active_layer(lyr_nm), active_layer = lyr_nm)
}

#' @rdname tr_layers
#' @export
tr_wkb <- function(x) {
  .vect_handle(x)$wkb_list()
}

#' @rdname tr_layers
#' @export
tr_wkt <- function(x) {
  .vect_handle(x)$wkt_vec()
}

#' @export
dim.terrio_vect <- function(x) {
  .vect_handle(x)$dims()
}

#' @export
names.terrio_vect <- function(x) {
  .vect_handle(x)$field_names()
}

#' @export
print.terrio_vect <- function(x, ...) {
  h <- .vect_handle(x)
  d <- h$dims()
  gt <- h$geom_type()
  ext <- h$extent()
  crs <- h$crs_info()
  drv <- h$driver_name()
  lname <- h$active_layer_name()
  fnames <- h$field_names()

  cat(sprintf("<terrio_vect> [%s | layer: %s | %s]\n", drv, lname, gt))
  cat(sprintf("  dimensions : %d feature(s), %d field(s)\n", d[1L], d[2L]))
  if (!anyNA(ext)) {
    cat(sprintf(
      "  extent     : %.6g, %.6g, %.6g, %.6g  (xmin, xmax, ymin, ymax)\n",
      ext[1L], ext[2L], ext[3L], ext[4L]
    ))
  }
  crs_lbl <- if (nzchar(crs$input)) crs$input else if (!is.na(crs$epsg)) paste0("EPSG:", crs$epsg) else "(none)"
  cat(sprintf("  coord. ref.: %s\n", crs_lbl))
  if (length(fnames)) {
    shown <- if (length(fnames) > 8L) c(fnames[1:8], "...") else fnames
    cat(sprintf("  fields     : %s\n", paste(shown, collapse = ", ")))
  }
  invisible(x)
}

#' @export
as.data.frame.terrio_vect <- function(x, row.names = NULL, optional = FALSE, geom = c("none", "wkt", "wkb"), ...) {
  geom <- match.arg(geom)
  h <- .vect_handle(x)
  n <- h$dims()[1L]
  lst <- h$attributes_df()
  df <- if (length(lst)) {
    as.data.frame(lst, stringsAsFactors = FALSE, check.names = FALSE)
  } else {
    data.frame(row.names = seq_len(n))
  }
  if (!is.null(row.names)) {
    rownames(df) <- row.names
  }
  if (geom != "none") {
    gcol <- "geometry"
    if (gcol %in% colnames(df)) {
      gcol <- paste0(geom, "_geometry")
      k <- 1L
      while (gcol %in% colnames(df)) {
        gcol <- sprintf("%s_geometry_%d", geom, k)
        k <- k + 1L
      }
    }
    if (geom == "wkt") {
      df[[gcol]] <- h$wkt_vec()
    } else {
      df[[gcol]] <- I(h$wkb_list())
    }
  }
  df
}

#' @export
`[.terrio_vect` <- function(x, i, j, ..., drop = FALSE) {
  h <- .vect_handle(x)
  n <- h$dims()[1L]
  sub_v <- if (missing(i)) {
    x
  } else {
    idx <- seq_len(n)[i]
    idx <- idx[!is.na(idx)]
    .new_terrio_vect(h$subset_rows(as.integer(idx)))
  }
  if (!missing(j)) {
    df <- as.data.frame(sub_v, geom = "none")[, j, drop = FALSE]
    crs_wkt <- tr_crs(sub_v)$wkt
    return(.vect_from_wkb_and_df(tr_wkb(sub_v), df, crs = crs_wkt, layer_name = h$active_layer_name()))
  }
  sub_v
}

as_wkb.terrio_vect <- function(x, ...) {
  if (!requireNamespace("wk", quietly = TRUE)) {
    stop("Package 'wk' is required for `as_wkb()`.", call. = FALSE)
  }
  crs_info <- tr_crs(x)
  crs_val <- if (!isTRUE(crs_info$is_empty) && nzchar(crs_info$wkt)) crs_info$wkt else NULL
  wk::new_wk_wkb(tr_wkb(x), crs = crs_val)
}

wk_crs.terrio_vect <- function(x) {
  crs_info <- tr_crs(x)
  if (isTRUE(crs_info$is_empty)) NULL else crs_info$wkt
}
