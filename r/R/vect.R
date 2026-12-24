# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

.new_terrio_vect <- function(
    handle,
    path = NULL,
    raw = NULL,
    raw_name = "memory.fgb",
    open_layer = "",
    active_layer = "",
    layer_selected = nzchar(trimws(open_layer)),
    filter_bbox = numeric(),
    skip = 0L,
    max_features = -1L,
    open_opt_keys = character(),
    open_opt_vals = character(),
    crs_overrides = list()) {
  env <- new.env(parent = emptyenv())
  env$handle <- handle
  env$path <- path
  env$raw <- raw
  env$raw_name <- raw_name
  env$open_layer <- open_layer
  env$active_layer <- active_layer
  env$layer_selected <- isTRUE(layer_selected)
  env$filter_bbox <- filter_bbox
  env$skip <- as.integer(skip)[1L]
  env$max_features <- as.integer(max_features)[1L]
  env$open_opt_keys <- as.character(open_opt_keys)
  env$open_opt_vals <- as.character(open_opt_vals)
  env$crs_overrides <- crs_overrides
  class(env) <- "terrio_vect"
  env
}

.env_field <- function(x, name) {
  get0(name, envir = x, inherits = FALSE)
}

# The per-layer CRS overrides of `x`. Reading the handle first migrates the scalar
# `crs_override` of an object saved before overrides were kept per layer.
.vect_crs_overrides <- function(x) {
  .vect_handle(x)
  .env_field(x, "crs_overrides") %||% list()
}

.vect_layer_selected <- function(x) {
  sel <- .env_field(x, "layer_selected")
  if (!is.null(sel)) {
    isTRUE(sel)
  } else {
    nzchar(trimws(.env_field(x, "open_layer") %||% ""))
  }
}

.clone_terrio_vect_meta <- function(
    x,
    handle,
    open_layer = .env_field(x, "open_layer") %||% "",
    active_layer = .env_field(x, "active_layer") %||% "",
    layer_selected = .vect_layer_selected(x),
    crs_overrides = .vect_crs_overrides(x)) {
  .new_terrio_vect(
    handle,
    path = .env_field(x, "path"),
    raw = .env_field(x, "raw"),
    raw_name = .env_field(x, "raw_name") %||% "memory.fgb",
    open_layer = open_layer,
    active_layer = active_layer,
    layer_selected = layer_selected,
    filter_bbox = .env_field(x, "filter_bbox") %||% numeric(),
    skip = .env_field(x, "skip") %||% 0L,
    max_features = .env_field(x, "max_features") %||% -1L,
    open_opt_keys = .env_field(x, "open_opt_keys") %||% character(),
    open_opt_vals = .env_field(x, "open_opt_vals") %||% character(),
    crs_overrides = crs_overrides
  )
}

.reopen_all_layers_vect_handle <- function(x) {
  bb <- as.double(.env_field(x, "filter_bbox") %||% numeric())
  sk <- as.integer(.env_field(x, "skip") %||% 0L)[1L]
  mf <- as.integer(.env_field(x, "max_features") %||% -1L)[1L]
  oo_keys <- as.character(.env_field(x, "open_opt_keys") %||% character())
  oo_vals <- as.character(.env_field(x, "open_opt_vals") %||% character())
  raw <- .env_field(x, "raw")
  path <- .env_field(x, "path")
  h <- if (!is.null(raw) && is.raw(raw)) {
    TrVect$open_bytes(raw, .env_field(x, "raw_name") %||% "rehydrated.fgb", "", bb, sk, mf, oo_keys, oo_vals)
  } else if (!is.null(path) && nzchar(path)) {
    tryCatch(TrVect$open_path(path, "", bb, sk, mf, oo_keys, oo_vals), error = function(e) {
      stop(
        sprintf(
          "Can't reopen this vector's source '%s' to reset layer selection: %s",
          .redact_url_query(path),
          conditionMessage(e)
        ),
        call. = FALSE
      )
    })
  } else {
    NULL
  }
  if (is.null(h)) {
    return(NULL)
  }
  crs_overrides <- .vect_crs_overrides(x)
  lyrs <- names(crs_overrides)
  known <- h$layer_names()
  for (k in seq_along(crs_overrides)) {
    if (!lyrs[[k]] %in% known) {
      warning(sprintf("Layer '%s' is no longer in this vector's source; its CRS override is dropped.", lyrs[[k]]), call. = FALSE)
      next
    }
    h <- h$with_active_layer(lyrs[[k]])$with_crs(as.character(crs_overrides[[k]])[1L])
  }
  list(handle = h, crs_overrides = crs_overrides[lyrs %in% known])
}

.vect_handle <- function(x) {
  if (!inherits(x, "terrio_vect")) {
    stop("Expected a `terrio_vect` object.", call. = FALSE)
  }
  handle <- .env_field(x, "handle")
  if (.tr_xptr_dead(handle)) {
    olyr <- as.character(.env_field(x, "open_layer") %||% "")[1L]
    alyr <- as.character(.env_field(x, "active_layer") %||% "")[1L]
    bb <- as.double(.env_field(x, "filter_bbox") %||% numeric())
    sk <- as.integer(.env_field(x, "skip") %||% 0L)[1L]
    mf <- as.integer(.env_field(x, "max_features") %||% -1L)[1L]
    oo_keys <- as.character(.env_field(x, "open_opt_keys") %||% character())
    oo_vals <- as.character(.env_field(x, "open_opt_vals") %||% character())
    raw <- .env_field(x, "raw")
    path <- .env_field(x, "path")
    if (!is.null(raw) && is.raw(raw)) {
      h <- TrVect$open_bytes(raw, .env_field(x, "raw_name") %||% "rehydrated.fgb", olyr, bb, sk, mf, oo_keys, oo_vals)
    } else if (!is.null(path) && nzchar(path) && file.exists(path)) {
      h <- TrVect$open_path(path, olyr, bb, sk, mf, oo_keys, oo_vals)
    } else if (!is.null(path) && nzchar(path)) {
      # Core opens subdataset strings such as ZARR:"store.zarr":/arr, which file.exists() misses.
      h <- tryCatch(TrVect$open_path(path, olyr, bb, sk, mf, oo_keys, oo_vals), error = function(e) {
        stop(sprintf("Can't reopen this vector's source '%s' after `readRDS()`: %s", .redact_url_query(path), conditionMessage(e)), call. = FALSE)
      })
    } else {
      stop(
        "This vector was built in memory, or derived from another, and did not survive `saveRDS()`/`readRDS()`. ",
        "Write it with `tr_write()` before saving, and save the file path.",
        call. = FALSE
      )
    }
    # The canonical name: `alyr` is the `layer=` the user passed, possibly another case.
    target_lyr <- if (nzchar(alyr)) h$with_active_layer(alyr)$active_layer_name() else h$active_layer_name()
    crs_override <- .env_field(x, "crs_override")
    crs_overrides <- .env_field(x, "crs_overrides") %||%
      if (!is.null(crs_override)) {
        # Objects saved before overrides were kept per layer hold one, set on the active layer.
        structure(list(as.character(crs_override)[1L]), names = target_lyr)
      } else {
        list()
      }
    # Replay by position: `[[` does not find an empty name, and a layer may be named "".
    lyrs <- names(crs_overrides)
    known <- h$layer_names()
    for (k in seq_along(crs_overrides)) {
      if (!lyrs[[k]] %in% known) {
        # The source changed since the object was saved: keep the other layers usable.
        warning(sprintf("Layer '%s' is no longer in this vector's source; its CRS override is dropped.", lyrs[[k]]), call. = FALSE)
        next
      }
      h <- h$with_active_layer(lyrs[[k]])$with_crs(as.character(crs_overrides[[k]])[1L])
    }
    x$crs_overrides <- crs_overrides[lyrs %in% known]
    x$crs_override <- NULL
    if (!identical(target_lyr, h$active_layer_name())) {
      h <- h$with_active_layer(target_lyr)
    }
    x$handle <- h
    handle <- h
  }
  handle
}

.vect_with_crs <- function(x, crs_str) {
  h <- .vect_handle(x)
  h_new <- h$with_crs(crs_str)
  lyr <- h$active_layer_name()
  ov <- .env_field(x, "crs_overrides") %||% list()
  # Replace by position, not `ov[[lyr]] <-`, which cannot address a layer named "".
  ov <- c(ov[!(names(ov) %in% lyr)], structure(list(crs_str), names = lyr))
  .clone_terrio_vect_meta(x, h_new, crs_overrides = ov)
}

`%||%` <- function(a, b) if (is.null(a)) b else a

#' Open or Construct a 'terrio' Vector Layer (`terrio_vect`)
#'
#' Opens vector datasets (`FlatGeobuf`, `GeoPackage`, `GeoJSON`, `GeoJSONSeq`,
#' `TopoJSON`, `Shapefile`, `KML`/`KMZ`, `GML`, `GPX`, `CSV`, `MapInfo`,
#' `CityJSON`, `PMTiles`, `MBTiles`, `Parquet` / `GeoParquet`), parses WKT/GeoJSON
#' strings, or converts `sf`, `nanoarrow_array_stream`, and coordinate `data.frame`
#' objects.
#'
#' @param x A file path, remote URL (on native builds with the `remote`
#'   feature enabled), WKT/GeoJSON text string, `raw` byte vector,
#'   `data.frame` / `matrix` of `(x, y)` coordinates, `sf`/`sfc`,
#'   'wk' vector (`wk::wkb()`, `wk::wkt()`, `wk::xy()`, ...),
#'   `nanoarrow_array_stream`, or `SpatVector`.
#' @param layer Optional layer name for multi-layer containers (`GeoPackage`,
#'   `KML`, `PMTiles`).
#' @param ext Optional spatial filter extent: a named numeric
#'   `c(xmin = , ymin = , xmax = , ymax = )` (in any order), `terra::ext()`,
#'   `sf::st_bbox()` or `terrio_bounds`, in the layer's CRS. Unnamed numerics are
#'   an error.
#' @param crs Coordinate reference system string when constructing from text,
#'   WKB, or coordinates. For `sf`, `sfc`, 'wk', `nanoarrow_array_stream`, and
#'   `SpatVector` input it replaces the object's own CRS. It is an error for a
#'   file, URL or raw bytes.
#' @param skip Number of initial features to skip (`0L` default).
#' @param max_features Maximum number of features to read (`-1L` for all).
#'   `ext`, `skip`, `max_features` and `open_options` apply when reading a file,
#'   URL or raw bytes; they are an error for other input.
#' @param geom_cols Character vector of length 2 naming coordinate columns when
#'   `x` is a point `data.frame` (defaults to auto-detecting `x`/`y` or
#'   `lon`/`lat`).
#' @param attrs Optional `data.frame` of feature attributes when `x` is a
#'   character vector of WKT geometries or a 'wk' vector. `bit64::integer64`
#'   columns are stored as 64-bit integer fields; when reading attributes
#'   with `as.data.frame()`, 64-bit integer fields with values outside
#'   `[-2^53, 2^53]` return `bit64::integer64` if optional 'bit64' is
#'   installed (or lossless `character` when 'bit64' is absent, when
#'   `options(terrio.use_bit64 = FALSE)` is set, or when a column contains
#'   `-2^63`, which 'bit64' reserves for `NA_integer64_`).
#' @param name Virtual filename hint when `x` is a `raw` vector.
#' @param open_options Driver open options as a named list, named vector
#'   (coerced to character), or `"KEY=VALUE"` character strings (e.g.
#'   `c(ZOOM_LEVEL = "2", CLIP = "NO")` for `PMTiles`/`MBTiles`,
#'   `X_POSSIBLE_NAMES`/`Y_POSSIBLE_NAMES` for `CSV`). Applies only when
#'   reading a file, URL or raw bytes.
#' @return An object of class `"terrio_vect"`. Saving a file- or URL-backed
#'   vector with `saveRDS()` stores the source location and `open_options`
#'   verbatim in plaintext (including any query-string or option credentials) so
#'   `readRDS()` can reopen it; avoid sharing `.rds` files saved with
#'   credential-bearing URLs or options.
#' @export
#' @examples
#' poly <- tr_vector("POLYGON ((-100 18, -98 18, -98 20, -100 20, -100 18))", crs = "EPSG:4326")
#' poly
#' tr_bounds(poly)
tr_vector <- function(
    x,
    layer = "",
    ext = NULL,
    crs = "",
    skip = 0L,
    max_features = -1L,
    geom_cols = NULL,
    attrs = NULL,
    name = "memory.geojson",
    open_options = character()) {
  oo <- .split_kv_options(open_options, "open_options")
  if (inherits(x, "terrio_vect")) {
    if (!is.null(ext) || !identical(as.integer(skip)[1L], 0L) || !identical(as.integer(max_features)[1L], -1L) || length(oo$keys) > 0L) {
      stop("`ext`, `skip`, `max_features` and `open_options` apply only when reading a file, URL or raw bytes.", call. = FALSE)
    }
    if (!is.null(crs) && !identical(crs, "")) {
      stop("`crs` doesn't apply to a `terrio_vect`; set it with `tr_assign_crs()`.", call. = FALSE)
    }
    if (nzchar(layer)) {
      lyr_nm <- as.character(layer)[1L]
      h <- .vect_handle(x)
      olyr <- .env_field(x, "open_layer") %||% ""
      crs_ov <- .vect_crs_overrides(x)
      if (!nzchar(trimws(lyr_nm)) && !(lyr_nm %in% h$layer_names()) && nzchar(trimws(olyr))) {
        reopened <- .reopen_all_layers_vect_handle(x)
        if (!is.null(reopened)) {
          h <- reopened$handle
          crs_ov <- reopened$crs_overrides
          olyr <- if (lyr_nm %in% h$layer_names()) lyr_nm else ""
        }
      }
      explicit <- nzchar(trimws(lyr_nm)) || (lyr_nm %in% h$layer_names())
      h_next <- h$with_active_layer(lyr_nm)
      return(.clone_terrio_vect_meta(
        x,
        h_next,
        open_layer = olyr,
        active_layer = if (explicit) lyr_nm else h_next$active_layer_name(),
        layer_selected = explicit,
        crs_overrides = crs_ov
      ))
    }
    return(x)
  }
  if (is.null(crs)) crs <- ""
  if (!is.numeric(skip) || length(skip) != 1L || is.na(skip) || skip < 0 || skip != floor(skip)) {
    stop("`skip` must be a non-negative integer.", call. = FALSE)
  }
  if (!is.numeric(max_features) || length(max_features) != 1L || is.na(max_features) || max_features < -1 || max_features != floor(max_features)) {
    stop("`max_features` must be `-1L` (all) or a non-negative integer.", call. = FALSE)
  }
  is_wk <- inherits(x, c("wk_vctr", "wk_rcrd"))
  if (!is_wk && is.character(x) && length(x) == 1L && is.null(attrs) && (is.na(x[1L]) || !nzchar(trimws(x[1L])))) {
    stop("`x` must be a non-empty file path, URL, or geometry string.", call. = FALSE)
  }
  # Only file paths, remote URLs and raw bytes are read with a filter; refuse it elsewhere rather than drop it.
  is_single_dataset_str <- !is_wk && is.character(x) && length(x) == 1L && !is.na(x[1L]) &&
    is.null(attrs) && (file.exists(x[1L]) || !isTRUE(tr_is_geometry_text_impl(x[1L])))
  from_memory <- is_wk || (!is.raw(x) && !is_single_dataset_str)
  if (from_memory && (!is.null(ext) || !identical(as.integer(skip)[1L], 0L) || !identical(as.integer(max_features)[1L], -1L) || length(oo$keys) > 0L)) {
    stop("`ext`, `skip`, `max_features` and `open_options` apply only when reading a file, URL or raw bytes.", call. = FALSE)
  }
  if (!from_memory && nzchar(crs)) {
    stop("`crs` doesn't apply to a file, URL or raw bytes, which carry their own; set it after reading with `tr_assign_crs()`.", call. = FALSE)
  }
  if (is_wk) {
    return(.wk_to_terrio_vect(
      x,
      attrs = attrs,
      layer_name = if (nzchar(layer)) as.character(layer)[1L] else "wk",
      crs_override = if (nzchar(crs)) as.character(crs)[1L] else NULL
    ))
  }
  if (inherits(x, "nanoarrow_array_stream")) {
    if (!is.null(attrs) || !is.null(geom_cols)) {
      stop("`attrs` and `geom_cols` do not apply to a `nanoarrow_array_stream`.", call. = FALSE)
    }
    return(tr_from_arrow(
      x,
      layer = if (nzchar(layer)) as.character(layer)[1L] else NULL,
      crs = if (nzchar(crs)) as.character(crs)[1L] else NULL
    ))
  }
  if (inherits(x, c("sf", "sfc", "SpatVector"))) {
    out <- as_terrio(x)
    if (nzchar(crs)) out <- tr_assign_crs(out, crs)
    return(out)
  }
  bbox_vec <- .normalize_filter_ext(ext)

  if (is.raw(x)) {
    nm_str <- as.character(name)[1L]
    lyr_str <- as.character(layer)[1L]
    sk_int <- as.integer(skip)[1L]
    mf_int <- as.integer(max_features)[1L]
    h <- TrVect$open_bytes(x, nm_str, lyr_str, bbox_vec, sk_int, mf_int, oo$keys, oo$vals)
    return(.new_terrio_vect(
      h,
      raw = x,
      raw_name = nm_str,
      open_layer = lyr_str,
      active_layer = h$active_layer_name(),
      layer_selected = nzchar(trimws(lyr_str)) || (nzchar(lyr_str) && lyr_str %in% h$layer_names()),
      filter_bbox = bbox_vec,
      skip = sk_int,
      max_features = mf_int,
      open_opt_keys = oo$keys,
      open_opt_vals = oo$vals
    ))
  }
  if (is.matrix(x) && is.numeric(x) && ncol(x) >= 2L) {
    df <- as.data.frame(x)
    if (is.null(colnames(x))) colnames(df)[1:2] <- c("x", "y")
    # An unnamed matrix takes its first two columns; a named one must name its coordinates.
    return(.vect_from_point_df(df, geom_cols = geom_cols, crs = crs))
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
        wk <- tmp$wkb_list()
        if (length(wk) != 1L) {
          stop(sprintf("Each element of `x` must be one geometry; one holds %d.", length(wk)), call. = FALSE)
        }
        wk[[1L]]
      })
      return(.vect_from_wkb_and_df(wkb_list, attr_df, crs = crs, layer_name = if (nzchar(layer)) layer else "layer"))
    }
    src <- x[1L]
    trimmed <- trimws(src)
    is_inline_geom <- !is.na(src) && isTRUE(tr_is_geometry_text_impl(src))
    if (is_inline_geom) {
      lname <- if (nzchar(layer)) layer else "geometry"
      h <- TrVect$from_text(trimmed, lname, as.character(crs)[1L])
      return(.new_terrio_vect(h))
    }
    norm_path <- if (file.exists(src)) normalizePath(src, mustWork = TRUE) else src
    lyr_str <- as.character(layer)[1L]
    sk_int <- as.integer(skip)[1L]
    mf_int <- as.integer(max_features)[1L]
    h <- TrVect$open_path(
      norm_path,
      lyr_str,
      bbox_vec,
      sk_int,
      mf_int,
      oo$keys,
      oo$vals
    )
    return(.new_terrio_vect(
      h,
      path = norm_path,
      open_layer = lyr_str,
      active_layer = h$active_layer_name(),
      layer_selected = nzchar(trimws(lyr_str)) || (nzchar(lyr_str) && lyr_str %in% h$layer_names()),
      filter_bbox = bbox_vec,
      skip = sk_int,
      max_features = mf_int,
      open_opt_keys = oo$keys,
      open_opt_vals = oo$vals
    ))
  }
  stop(sprintf("Cannot construct `terrio_vect` from object of class '%s'.", class(x)[1L]), call. = FALSE)
}

# Normalize an extent (named numeric, `terrio_bounds`, `SpatExtent`, or `sf` `bbox`)
# into Rust `VectorOpenOptions::spatial_filter` order `(min_x, min_y, max_x, max_y)`.
.normalize_filter_ext <- function(ext) {
  if (is.null(ext)) {
    return(numeric())
  }
  b <- .ext_terra_order(ext)
  if (is.null(b)) {
    stop("`ext` must be a named numeric vector `c(xmin = , ymin = , xmax = , ymax = )`, `sf::st_bbox()`, `terra::ext()`, or a `terrio_bounds` object.", call. = FALSE)
  }
  c(b[1L], b[3L], b[2L], b[4L])
}

.vect_from_point_df <- function(df, geom_cols = NULL, crs = "") {
  cn <- colnames(df)
  if (is.null(geom_cols)) {
    x_hits <- which(!is.na(match(tolower(cn), c("x", "lon", "lng", "longitude", "easting"))))
    y_hits <- which(!is.na(match(tolower(cn), c("y", "lat", "latitude", "northing"))))
    if (length(x_hits) > 1L) {
      stop(sprintf("Ambiguous x-coordinate columns (%s); specify `geom_cols = c(...)`.", paste(cn[x_hits], collapse = ", ")), call. = FALSE)
    }
    if (length(y_hits) > 1L) {
      stop(sprintf("Ambiguous y-coordinate columns (%s); specify `geom_cols = c(...)`.", paste(cn[y_hits], collapse = ", ")), call. = FALSE)
    }
    if (length(x_hits) == 0L || length(y_hits) == 0L) {
      stop("Could not infer coordinate columns in `data.frame`; specify `geom_cols = c('x', 'y')`.", call. = FALSE)
    }
    geom_cols <- cn[c(x_hits[1L], y_hits[1L])]
  }
  if (length(geom_cols) != 2L || !all(geom_cols %in% cn)) {
    stop(sprintf("`geom_cols` must name two columns of `x`; it has %s.", paste(cn, collapse = ", ")), call. = FALSE)
  }
  xs <- .coord_double(df[[geom_cols[1L]]])
  ys <- .coord_double(df[[geom_cols[2L]]])
  attr_df <- df[, setdiff(cn, geom_cols), drop = FALSE]
  p <- .prepare_vect_attrs(attr_df, length(xs))
  h <- TrVect$from_points(
    xs,
    ys,
    p$col_names,
    p$col_types,
    p$cols_list,
    as.character(crs)[1L],
    "points"
  )
  .new_terrio_vect(h)
}

.use_bit64 <- function() {
  isTRUE(getOption("terrio.use_bit64", TRUE)) && requireNamespace("bit64", quietly = TRUE)
}

.prepare_vect_attrs <- function(attr_df, n_geom) {
  if (ncol(attr_df) > 0L && nrow(attr_df) != n_geom) {
    stop(
      sprintf("Attribute row count (%d) does not match geometry count (%d).", nrow(attr_df), n_geom),
      call. = FALSE
    )
  }
  n_cols <- ncol(attr_df)
  col_names <- if (n_cols > 0L) as.character(colnames(attr_df)) else character()
  col_types <- character(n_cols)
  cols_list <- vector("list", n_cols)

  for (j in seq_len(n_cols)) {
    col <- attr_df[[j]]
    if (inherits(col, "POSIXt")) col <- format(col)
    if (is.list(col)) {
      stop(sprintf("Unsupported list attribute column '%s' (class '%s'); convert it to an atomic vector first.", col_names[j], class(col)[1L]), call. = FALSE)
    }
    if (!is.null(dim(col))) {
      stop(sprintf("Unsupported matrix/array attribute column '%s'; convert it to atomic vectors first.", col_names[j]), call. = FALSE)
    }
    if (is.factor(col)) col <- as.character(col)
    if (inherits(col, "Date")) {
      col_types[j] <- "date"
      cols_list[[j]] <- format(col, "%Y-%m-%d")
    } else if (inherits(col, "integer64")) {
      if (!is.double(col)) {
        stop(sprintf("Invalid `integer64` attribute column '%s': expected double storage mode.", col_names[j]), call. = FALSE)
      }
      col_types[j] <- "integer64"
      cols_list[[j]] <- unclass(col)
    } else if (is.integer(col)) {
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
  list(col_names = col_names, col_types = col_types, cols_list = cols_list)
}

.vect_from_wkb_and_df <- function(wkb_list, attr_df, crs = "", layer_name = "layer") {
  p <- .prepare_vect_attrs(attr_df, length(wkb_list))
  wkb_clean <- lapply(wkb_list, function(el) if (is.null(el)) raw(0) else as.raw(el))
  h <- TrVect$from_wkb(
    wkb_clean,
    p$col_names,
    p$col_types,
    p$cols_list,
    as.character(crs)[1L],
    as.character(layer_name)[1L]
  )
  .new_terrio_vect(h)
}

#' List Vector Layers
#'
#' Lists the layer names of a vector file or `terrio_vect`, as Python's
#' `terrio.list_layers()` does.
#'
#' @param x A file path, remote URL (on native builds with the `remote`
#'   feature enabled), or `terrio_vect`.
#' @return A character vector of layer names.
#' @export
#' @examples
#' v <- tr_vector("POINT (-99.13 19.43)", crs = "EPSG:4326")
#' tr_list_layers(v)
tr_list_layers <- function(x) {
  if (inherits(x, "terrio_vect")) {
    return(.vect_handle(x)$layer_names())
  }
  if (is.character(x) && length(x) == 1L) {
    src <- x[1L]
    norm_path <- if (file.exists(src)) normalizePath(src, mustWork = TRUE) else src
    return(tr_list_layers_impl(norm_path))
  }
  stop("`tr_list_layers()` expects a file path or `terrio_vect`.", call. = FALSE)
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
  cat("<terrio_vect> layer: ", h$active_layer_name(), "\n", sep = "")
  cat(h$info_text())
  invisible(x)
}

#' @export
as.data.frame.terrio_vect <- function(x, row.names = NULL, optional = FALSE, geometry = c("none", "wkt", "wkb"), ...) {
  optional <- .scalar_lgl(optional, "optional")
  geometry <- match.arg(geometry)
  h <- .vect_handle(x)
  n <- h$dims()[1L]
  lst <- h$attributes_df(.use_bit64())
  df <- if (length(lst)) {
    lst <- lapply(lst, function(col) if (is.list(col)) I(col) else col)
    as.data.frame(lst, stringsAsFactors = FALSE, check.names = FALSE)
  } else {
    data.frame(row.names = seq_len(n))
  }
  if (!is.null(row.names)) {
    rownames(df) <- row.names
  }
  if (geometry != "none") {
    gcol <- "geometry"
    if (gcol %in% colnames(df)) {
      gcol <- paste0(geometry, "_geometry")
      k <- 1L
      while (gcol %in% colnames(df)) {
        gcol <- sprintf("%s_geometry_%d", geometry, k)
        k <- k + 1L
      }
    }
    if (geometry == "wkt") {
      df[[gcol]] <- h$wkt_vec()
    } else {
      df[[gcol]] <- I(h$wkb_list())
    }
  }
  df
}

#' @export
`$.terrio_vect` <- function(x, name) {
  h <- .vect_handle(x)
  idx <- match(as.character(name)[1L], h$field_names())
  if (is.na(idx)) {
    return(NULL)
  }
  h$subset_cols(as.integer(idx))$attributes_df(.use_bit64())[[1L]]
}

#' @export
`[.terrio_vect` <- function(x, i, j, ..., drop = FALSE) {
  if (!missing(drop)) drop <- .scalar_lgl(drop, "drop")
  h <- .vect_handle(x)
  n <- h$dims()[1L]
  sub_v <- if (missing(i)) {
    x
  } else {
    idx <- seq_len(n)[i]
    if (anyNA(idx)) {
      stop(sprintf("Feature index out of range: the layer has %d features.", n), call. = FALSE)
    }
    .new_terrio_vect(h$subset_rows(as.integer(idx)))
  }
  if (!missing(j)) {
    fnames <- h$field_names()
    col_idx <- if (is.character(j)) {
      m <- match(j, fnames)
      if (anyNA(m)) {
        stop(sprintf("Unknown field name(s): %s", paste(j[is.na(m)], collapse = ", ")), call. = FALSE)
      }
      if (anyDuplicated(j)) {
        stop(sprintf("Duplicate field name(s): %s", paste(unique(j[duplicated(j)]), collapse = ", ")), call. = FALSE)
      }
      as.integer(m)
    } else if (is.logical(j)) {
      if (anyNA(j)) {
        stop("Invalid column subscript: `NA` is not permitted.", call. = FALSE)
      }
      if (!length(j) %in% c(0L, 1L, length(fnames))) {
        stop(
          sprintf("Logical column subscript must have length 1 or %d, not %d.", length(fnames), length(j)),
          call. = FALSE
        )
      }
      as.integer(seq_along(fnames)[j])
    } else if (is.numeric(j)) {
      if (anyNA(j)) {
        stop("Invalid column subscript: `NA` is not permitted.", call. = FALSE)
      }
      if (any(!is.finite(j) | j != trunc(j) | abs(j) > .Machine$integer.max)) {
        stop("Numeric column subscripts must be finite whole numbers within integer range.", call. = FALSE)
      }
      # As in base R, a zero selects nothing.
      idx <- as.integer(j)
      idx <- idx[idx != 0L]
      if (any(idx < 0L)) {
        if (any(idx > 0L)) {
          stop("Cannot mix positive and negative column subscripts.", call. = FALSE)
        }
        if (any(abs(idx) > length(fnames))) {
          stop(sprintf("Column index out of range: the layer has %d fields.", length(fnames)), call. = FALSE)
        }
        seq_along(fnames)[idx]
      } else {
        idx
      }
    } else {
      stop("Invalid column subscript type.", call. = FALSE)
    }
    return(.new_terrio_vect(.vect_handle(sub_v)$subset_cols(col_idx)))
  }
  sub_v
}

# Coordinates as doubles: a factor column gives its labels, not its level codes; reject
# non-numeric columns and non-finite (Inf/-Inf) coordinates while allowing NA.
.coord_double <- function(v) {
  if (inherits(v, "integer64")) {
    if (!is.double(v)) {
      stop("Invalid `integer64` coordinate column: expected double storage mode.", call. = FALSE)
    }
    if (!requireNamespace("bit64", quietly = TRUE)) {
      stop("Package 'bit64' is required to convert `integer64` coordinate columns.", call. = FALSE)
    }
    out <- as.double(v)
  } else if (is.factor(v)) {
    raw_chr <- as.character(v)
    out <- suppressWarnings(as.double(raw_chr))
    if (any(!is.na(raw_chr) & is.na(out))) {
      stop("Coordinate column contains non-numeric values.", call. = FALSE)
    }
  } else if (is.numeric(v)) {
    out <- as.double(v)
  } else {
    stop(sprintf("Coordinate column must be numeric, not '%s'.", class(v)[1L]), call. = FALSE)
  }
  if (any(is.infinite(out))) {
    stop("Coordinate column contains non-finite (`Inf`/`-Inf`) values.", call. = FALSE)
  }
  out
}

#' Reproject a Vector Layer to Another Coordinate Reference System
#'
#' Reprojects the active layer of `x` into `crs` using pure-Rust `terrio-crs`
#' (`terrio::vector::reproject_layer`, matching Python's `Layer.to_crs()` and
#' `ogr2ogr -t_srs` without `libproj` or `libgdal`). Attributes, field types,
#' feature IDs, layer name, and missing (`NA`) geometries are preserved. Z/M
#' coordinates are preserved for 2D reprojections; when the source or target
#' CRS is geocentric, coordinates are transformed in 3D (treating absent input
#' Z as 0) and output geometries retain a Z coordinate, so 2D features gain Z.
#' Returns a single-layer in-memory `terrio_vect`; because [tr_write()] returns
#' the written file path without attaching it to the object, save that path or
#' reopen it with [tr_vector()] before calling `saveRDS()`.
#'
#' @param x A `terrio_vect`, or an object accepted by [tr_vector()] (`sf`,
#'   `SpatVector`, `wk` geometry vector, file path, WKT/GeoJSON string).
#' @param crs Target CRS string (`"EPSG:3857"`, WKT, PROJ, PROJJSON).
#' @return A reprojected `terrio_vect`.
#' @export
#' @examples
#' v <- tr_vector(c("POINT (-99.1332 19.4326)", "POINT (-98.2 19.0)"),
#'                attrs = data.frame(id = 1:2), crs = "EPSG:4326")
#' v_utm <- tr_to_crs(v, "EPSG:3857")
#' tr_crs(v_utm)$epsg
tr_to_crs <- function(x, crs) {
  if (!inherits(x, "terrio_vect")) {
    x <- tr_vector(x)
  }
  if (!is.character(crs) || length(crs) != 1L || is.na(crs) || !nzchar(trimws(crs))) {
    stop("`crs` must be a non-empty character string.", call. = FALSE)
  }
  .new_terrio_vect(.vect_handle(x)$to_crs(crs))
}
