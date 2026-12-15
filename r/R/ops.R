# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

#' Crop and optionally Mask a Raster
#'
#' Crops a `terrio_rast` to an extent, snapped outward to the source grid as `gdal raster clip --bbox` does (the
#' extent must lie within the raster), or a
#' vector cutline (`terrio_vect`, `sf`, `SpatVector`, WKT/GeoJSON string) using
#' lazy window reads. When `mask = TRUE` and `y` is a polygon vector, pixels
#' outside the polygon(s) are set to nodata (`NA`).
#'
#' @param r A `terrio_rast`.
#' @param y A named numeric extent `c(xmin = , ymin = , xmax = , ymax = )`, `terra::ext()`,
#'   `sf::st_bbox()`, `terrio_ext`,
#'   `terrio_vect`, `terrio_rast` (uses its extent), `sf`, `SpatVector`, or
#'   WKT/GeoJSON string.
#' @param mask Logical; mask pixels outside vector polygons to nodata when
#'   `TRUE`.
#' @param touches Logical; include all boundary-touched pixels when `mask = TRUE`.
#' @return A cropped (and optionally masked) `terrio_rast`.
#' @export
#' @examples
#' r <- tr_rast(matrix(seq_len(100), 10, 10, byrow = TRUE),
#'              ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10), crs = "EPSG:4326")
#' poly <- tr_vect("POLYGON ((2 2, 8 2, 8 8, 2 8, 2 2))", crs = "EPSG:4326")
#' rc <- tr_crop(r, poly, mask = TRUE)
#' dim(rc)
tr_crop <- function(r, y, mask = FALSE, touches = FALSE) {
  ext <- if (inherits(y, "terrio_rast")) .ext_internal(y) else .ext_terra_order(y)
  if (!is.null(ext)) {
    h <- .with_rast_io(r, function(rh) tr_crop_bbox_impl(rh, ext))
    return(.new_terrio_rast(h))
  }
  v <- if (inherits(y, "terrio_vect")) y else tr_vect(y)
  h <- .with_rast_io(r, function(rh) {
    tr_crop_vect_impl(rh, .vect_handle(v), isTRUE(mask), isTRUE(touches))
  })
  .new_terrio_rast(h)
}

#' Reproject and Resample a Raster (`terrio::ops::warp`)
#'
#' Reprojects, resamples, and aligns a `terrio_rast` to a target coordinate
#' reference system, pixel resolution, bounding extent, or output grid dimension
#' using pure-Rust `terrio-crs` (matching GDAL 3.13 transformations without
#' `libproj` or `libgdal`).
#'
#' @param r A `terrio_rast`.
#' @param crs Target CRS string (`"EPSG:3857"`, WKT, PROJ, PROJJSON), or a
#'   template `terrio_rast` from which `crs`, `ext`, and `size` are inherited.
#' @param res Optional target resolution `c(xres, yres)` (or scalar).
#' @param ext Optional target extent `c(xmin, xmax, ymin, ymax)`.
#' @param size Optional integer output dimensions `c(ncol, nrow)`.
#' @param method Resampling kernel: `"bilinear"` (default), `"nearest"`,
#'   `"cubic"`, `"cubicspline"`, `"lanczos"`, `"average"`, `"rms"`, `"mode"`,
#'   `"min"`, `"max"`, `"med"`, `"q1"`, `"q3"`, or `"sum"`.
#' @param tap Logical; align output extent to multiples of target resolution
#'   (`-tap`).
#' @param src_crs Optional override for source CRS when missing on `r`.
#' @return A warped `terrio_rast`.
#' @export
#' @examples
#' r <- tr_rast(matrix(runif(64), 8, 8), ext = c(xmin = -100, ymin = 18, xmax = -98, ymax = 20), crs = "EPSG:4326")
#' rw <- tr_warp(r, "EPSG:3857", method = "bilinear")
#' tr_crs(rw)$epsg
tr_warp <- function(
    r,
    crs = NULL,
    res = NULL,
    ext = NULL,
    size = NULL,
    method = "bilinear",
    tap = FALSE,
    src_crs = NULL) {
  if (inherits(crs, "terrio_rast")) {
    tmpl <- crs
    crs <- tr_crs(tmpl)$wkt
    if (is.null(ext)) ext <- tr_ext(tmpl)
    if (is.null(size) && is.null(res)) {
      d <- dim(tmpl)
      size <- c(d[2L], d[1L])
    }
  }
  dst_str <- if (is.null(crs)) "" else as.character(crs)[1L]
  src_str <- if (is.null(src_crs)) "" else as.character(src_crs)[1L]
  res_vec <- if (is.null(res)) numeric() else as.double(res)
  ext_vec <- if (is.null(ext)) numeric() else (.ext_terra_order(ext) %||% .ext_internal(ext))
  sz_vec <- if (is.null(size)) integer() else as.integer(size)

  h <- .with_rast_io(r, function(rh) {
    tr_warp_impl(
      rh,
      dst_str,
      src_str,
      res_vec,
      ext_vec,
      sz_vec,
      as.character(method)[1L],
      isTRUE(tap)
    )
  })
  .new_terrio_rast(h)
}

#' Project Coordinates, Vectors, or Rasters Between Coordinate Reference Systems
#'
#' `tr_project_xy()` transforms 2D coordinate matrices or data frames from
#' `from_crs` to `to_crs` via `terrio::crs::Transformer`. `tr_project()`
#' reprojects either a `terrio_vect` or `terrio_rast`.
#'
#' @param xy A 2-column numeric matrix, `data.frame` (first two numeric columns
#'   or `x`/`y`), or length-2 numeric vector `c(x, y)`.
#' @param from_crs,to_crs Source and destination CRS strings (`"EPSG:4326"`,
#'   WKT, PROJ, PROJJSON).
#' @return For `tr_project_xy()`, a 2-column numeric matrix with columns `"x"`
#'   and `"y"` (or `data.frame` when `xy` is a `data.frame`). For `tr_project()`,
#'   a reprojected `terrio_vect` or `terrio_rast`.
#' @export
#' @examples
#' tr_project_xy(cbind(-99.1332, 19.4326), "EPSG:4326", "EPSG:3857")
tr_project_xy <- function(xy, from_crs, to_crs) {
  is_df <- is.data.frame(xy)
  if (is.numeric(xy) && is.null(dim(xy)) && length(xy) == 2L) {
    xy <- matrix(xy, nrow = 1L, ncol = 2L)
  }
  if (is_df) {
    nms <- colnames(xy)
    xy_cols <- if (!is.null(nms) && all(c("x", "y") %in% nms)) {
      c(match("x", nms), match("y", nms))
    } else {
      num_idx <- which(vapply(xy, is.numeric, logical(1L)))
      if (length(num_idx) < 2L) {
        stop("`xy` data.frame must have `x` and `y` columns or at least two numeric columns.", call. = FALSE)
      }
      num_idx[1:2]
    }
    xs <- as.double(xy[[xy_cols[1L]]])
    ys <- as.double(xy[[xy_cols[2L]]])
  } else if (is.matrix(xy) && ncol(xy) >= 2L) {
    nms <- colnames(xy)
    xy_cols <- if (!is.null(nms) && all(c("x", "y") %in% nms)) {
      c(match("x", nms), match("y", nms))
    } else {
      c(1L, 2L)
    }
    xs <- as.double(xy[, xy_cols[1L]])
    ys <- as.double(xy[, xy_cols[2L]])
  } else {
    stop("`xy` must be a 2-column matrix, data.frame, or length-2 numeric vector.", call. = FALSE)
  }
  out <- tr_project_xy_impl(xs, ys, as.character(from_crs)[1L], as.character(to_crs)[1L])
  if (is_df) {
    res_df <- xy
    res_df[[xy_cols[1L]]] <- out$x
    res_df[[xy_cols[2L]]] <- out$y
    return(res_df)
  }
  cbind(x = out$x, y = out$y)
}

#' @rdname tr_project_xy
#' @param x A `terrio_vect` or `terrio_rast`.
#' @param crs Destination CRS string.
#' @param ... Forwarded to [tr_warp()] when `x` is a `terrio_rast`.
#' @export
tr_project <- function(x, crs, ...) {
  if (inherits(x, "terrio_vect")) {
    h <- .vect_handle(x)$reproject(as.character(crs)[1L])
    return(.new_terrio_vect(h))
  }
  if (inherits(x, "terrio_rast")) {
    return(tr_warp(x, crs = crs, ...))
  }
  stop("`tr_project()` supports `terrio_vect` and `terrio_rast`.", call. = FALSE)
}



#' Exact Fractional-Coverage Zonal Statistics
#'
#' Computes zonal reductions of a `terrio_rast` over polygon zones
#' (`terrio_vect`, `sf`, `SpatVector`, WKT/GeoJSON). When `weights = "area"`
#' (the default), uses `exactextract`-grade analytical polygon-cell intersection
#' fractions (`fractional = TRUE`).
#'
#' @param r A `terrio_rast`.
#' @param zones_vect Polygon zones (`terrio_vect`, `sf`, `SpatVector`, or
#'   WKT/GeoJSON string).
#' @param stats Character vector of statistics to compute: `"mean"`, `"sd"`
#'   (or `"std_dev"`), `"min"`, `"max"`, `"sum"`, `"count"`, `"median"`,
#'   `"variance"`, `"cv"`, `"mode"`, `"minority"`, `"variety"`, or arbitrary
#'   quantiles `"quantile_25"`, `"quantile_50"`, `"quantile_90"`, etc.
#' @param weights Either `"area"` (default, exact fractional pixel coverage) or
#'   `"none"` (pixel-center or `touches` inclusion).
#' @param weight_rast Optional secondary `terrio_rast` providing per-pixel
#'   weights (`weighted_mean`, `weighted_sum`, `weighted_std_dev`).
#' @param touches Logical; include all boundary-touched pixels when
#'   `weights = "none"`.
#' @param bind Logical; when `FALSE` (default), returns only the newly computed
#'   zonal statistic columns (or all columns including zone attributes when
#'   `TRUE`).
#' @return A `data.frame` with one row per polygon zone.
#' @export
#' @examples
#' r <- tr_rast(matrix(seq_len(16), 4, 4, byrow = TRUE),
#'              ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:4326")
#' z <- tr_vect("POLYGON ((0.5 0.5, 3.5 0.5, 3.5 3.5, 0.5 3.5, 0.5 0.5))",
#'              crs = "EPSG:4326")
#' tr_zonal(r, z, stats = c("mean", "min", "max", "quantile_50"))
tr_zonal <- function(
    r,
    zones_vect,
    stats = c("mean", "sd", "min", "max"),
    weights = c("area", "none"),
    weight_rast = NULL,
    touches = FALSE,
    bind = FALSE) {
  weights <- match.arg(weights)
  if (!inherits(zones_vect, "terrio_vect")) {
    zones_vect <- tr_vect(zones_vect)
  }
  orig_cols <- names(zones_vect)
  fractional <- identical(weights, "area")

  lst <- if (!is.null(weight_rast)) {
    .with_rast_io(r, function(rh) {
      .with_rast_io(weight_rast, function(wh) {
        tr_zonal_weighted_impl(
          rh,
          .vect_handle(zones_vect),
          wh,
          as.character(stats),
          fractional,
          isTRUE(touches)
        )
      })
    })
  } else {
    .with_rast_io(r, function(rh) {
      tr_zonal_impl(
        rh,
        .vect_handle(zones_vect),
        as.character(stats),
        fractional,
        isTRUE(touches)
      )
    })
  }
  df <- as.data.frame(lst, stringsAsFactors = FALSE, check.names = FALSE)
  n_orig <- length(orig_cols)
  if (!isTRUE(bind) && n_orig > 0L && ncol(df) > n_orig) {
    df <- df[, seq.int(n_orig + 1L, ncol(df)), drop = FALSE]
  }
  if (isTRUE(bind) && n_orig > 0L && ncol(df) > n_orig) {
    stat_idx <- seq.int(n_orig + 1L, ncol(df))
    colnames(df)[stat_idx] <- sub("^__z__?", "", colnames(df)[stat_idx])
  } else {
    colnames(df) <- sub("^__z__?", "", colnames(df))
  }
  df
}


#' Digital Elevation Model (DEM) Terrain Derivatives
#'
#' Computes GDAL 3.13-conformant terrain analysis products (`"hillshade"`,
#' `"slope"`, `"aspect"`, `"TRI"`, `"TPI"`, `"roughness"`) on a `terrio_rast`.
#'
#' @param r A `terrio_rast`.
#' @param mode Terrain product: `"hillshade"`, `"slope"`, `"aspect"`, `"TRI"`,
#'   `"TPI"`, or `"roughness"`.
#' @param band 1-based band index (default `1L`).
#' @param z_factor Vertical exaggeration factor (default `1`).
#' @param scale Optional horizontal-to-vertical unit ratio (e.g. `111120` for
#'   geographic degrees vs. elevation in meters).
#' @param azimuth,altitude Illumination azimuth (default `315`) and altitude
#'   angle in degrees (default `45`) for `"hillshade"`.
#' @param alg Optional algorithm selector: `"horn"` (default) or
#'   `"zevenbergen_thorne"` for slope/aspect; `"riley"` or `"wilson"` for TRI;
#'   `"multidirectional"`, `"combined"`, or `"igor"` for hillshade.
#' @param slope_percent Logical; express slope as percent rather than degrees.
#' @param compute_edges Logical; extrapolate 3x3 neighborhoods at raster borders
#'   (default `TRUE`).
#' @return A `terrio_rast`.
#' @export
#' @examples
#' m <- outer(seq(-2, 2, length.out = 16), seq(-2, 2, length.out = 16),
#'            function(x, y) 500 * exp(-(x^2 + y^2)))
#' dem <- tr_rast(m, ext = c(xmin = 0, ymin = 0, xmax = 1600, ymax = 1600), crs = "EPSG:3857")
#' slp <- tr_dem(dem, "slope")
#' summary(tr_values(slp))
tr_dem <- function(
    r,
    mode = c("hillshade", "slope", "aspect", "TRI", "TPI", "roughness"),
    band = 1L,
    z_factor = 1,
    scale = NULL,
    azimuth = 315,
    altitude = 45,
    alg = "",
    slope_percent = FALSE,
    compute_edges = TRUE) {
  mode <- match.arg(mode)
  has_sc <- !is.null(scale) && !is.na(scale)
  sc_val <- if (has_sc) as.double(scale)[1L] else 1.0
  h <- .with_rast_io(r, function(rh) {
    tr_dem_impl(
      rh,
      mode,
      as.integer(band)[1L],
      as.double(z_factor)[1L],
      sc_val,
      has_sc,
      as.double(azimuth)[1L],
      as.double(altitude)[1L],
      as.character(alg)[1L],
      isTRUE(slope_percent),
      isTRUE(compute_edges)
    )
  })
  .new_terrio_rast(h)
}
