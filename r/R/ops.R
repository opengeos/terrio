# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

#' Clip a Raster to an Extent or Vector, Optionally Masking
#'
#' Clips a `terrio_rast` to an extent, snapped to the source grid according to
#' `snap` (`"out"` by default, matching `gdal raster clip --bbox`; `"in"` keeps
#' only whole pixels inside the extent; `"near"` snaps each in-bounds edge to
#' the nearest pixel boundary, breaking half-pixel ties outward), or to the
#' bounds of a vector (`terrio_vect`, `sf`, `SpatVector`, 'wk' vector,
#' WKT/GeoJSON string) as `gdal raster clip --geometry --only-bbox` does, using
#' lazy window reads (overhangs beyond GDAL's 0.001-pixel boundary tolerance are
#' rejected in all `snap` modes). With `mask = TRUE` and a polygon vector
#' `y`, the raster is instead warped with the polygons as a cutline and cropped
#' to them, as `gdalwarp -cutline -crop_to_cutline` does (see [tr_warp()]):
#' pixels outside the polygon(s) become nodata, and a raster with no nodata
#' value keeps `0` there.
#'
#' @param x A `terrio_rast`.
#' @param y A named numeric extent `c(xmin = , ymin = , xmax = , ymax = )`,
#'   `terra::ext()`, `sf::st_bbox()`, `terrio_bounds`,
#'   `terrio_vect`, `terrio_rast` (uses its extent), `sf`, `SpatVector`, 'wk' vector, or
#'   WKT/GeoJSON string. An `sf::st_bbox()` in another CRS than `x` is an
#'   error.
#' @param mask Logical; when `TRUE`, set pixels outside the polygons in `y` to
#'   nodata and crop to them. A raster with no nodata value keeps `0` there.
#' @param all_touched Logical; include every pixel the polygons touch when
#'   `mask = TRUE` (passed as `cutline_all_touched` to [tr_warp()]).
#' @param snap Grid snapping rule for unmasked clips (`mask = FALSE`): `"out"`
#'   (default, matching `gdal raster clip --bbox`), `"in"` (whole pixels inside
#'   the extent), or `"near"` (nearest pixel boundary for an in-bounds extent,
#'   breaking half-pixel ties outward). Overhangs beyond GDAL's 0.001-pixel
#'   boundary tolerance are rejected in all modes, and the snapped window must
#'   cover at least one whole pixel.
#' @return A clipped `terrio_rast`.
#' @export
#' @examples
#' r <- tr_raster(matrix(seq_len(100), 10, 10, byrow = TRUE),
#'                ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10), crs = "EPSG:4326")
#' tr_clip(r, c(xmin = 2.2, ymin = 2.2, xmax = 7.8, ymax = 7.8), snap = "in")
#' poly <- tr_vector("POLYGON ((2 2, 8 2, 8 8, 2 8, 2 2))", crs = "EPSG:4326")
#' rc <- tr_clip(r, poly, mask = TRUE)
#' dim(rc)
tr_clip <- function(x, y, mask = FALSE, all_touched = FALSE, snap = c("out", "in", "near")) {
  mask <- .scalar_lgl(mask, "mask")
  all_touched <- .scalar_lgl(all_touched, "all_touched")
  if (all_touched && !mask) {
    stop("`all_touched = TRUE` requires `mask = TRUE`.", call. = FALSE)
  }
  snap <- if (missing(snap)) "out" else tolower(trimws(.scalar_str(snap, "snap")))
  if (!snap %in% c("out", "in", "near")) {
    stop("`snap` must be `\"out\"`, `\"in\"`, or `\"near\"`.", call. = FALSE)
  }
  .check_bbox_crs(y, x)
  if (inherits(y, "terrio_rast") && !.same_crs(tr_crs(y), tr_crs(x))) {
    stop("`y`'s CRS differs from `x`'s; reproject it first, e.g. with `tr_warp()`.", call. = FALSE)
  }
  ext <- if (inherits(y, "terrio_rast")) .ext_internal(y) else .ext_terra_order(y)
  if (!is.null(ext)) {
    if (mask) {
      stop("`mask = TRUE` needs polygons for `y`; an extent or a raster only clips.", call. = FALSE)
    }
    h <- .with_rast_io(x, function(rh) tr_crop_bbox_impl(rh, ext, snap))
    return(.new_terrio_rast(h))
  }
  v <- if (inherits(y, "terrio_vect")) y else tr_vector(y)
  if (mask) {
    if (!identical(snap, "out")) {
      stop("`snap` applies only to unmasked clips (`mask = FALSE`); `mask = TRUE` warps with `crop_to_cutline = TRUE`.", call. = FALSE)
    }
    old_caller <- .warn_context$caller
    .warn_context$caller <- "tr_clip"
    on.exit(.warn_context$caller <- old_caller, add = TRUE)
    return(tr_warp(x, cutline = v, crop_to_cutline = TRUE, cutline_all_touched = all_touched))
  }
  h <- .with_rast_io(x, function(rh) tr_crop_vect_impl(rh, .vect_handle(v), snap))
  .new_terrio_rast(h)
}

#' Clip Vector Features to an Extent, Geometry, or Template
#'
#' Clips vector features to an axis-aligned extent, polygon/multipolygon
#' geometry, or vector/raster template (`terrio::ops::vector_clip`, matching
#' `gdal vector clip` and Python's `terrio.clip_vector()`).
#'
#' @details
#' Clipping never reprojects `x`. When a clip region carries a CRS (via `crs`,
#' GeoJSON, or a CRS-bearing `ext`, `geometry`, or `like`), only the clip
#' region is transformed into the input layer's CRS. Points retain their
#' coordinates, line cuts interpolate source Z/M coordinates, and clipped
#' polygon topology is constructed in XY. Output feature IDs are sequential
#' starting from 1. When `x` is a local FlatGeobuf, GeoPackage, or GeoParquet
#' file and the clip region carries no CRS of its own (for example, a plain
#' numeric `ext` or WKT `geometry`/`like` with `crs = NULL`), only features
#' intersecting the clip bounds are read from disk (so features outside those
#' bounds are not decoded or validated); when the clip region carries a CRS,
#' the full input layer is read first so its CRS is known before transforming
#' the region.
#'
#' @param x A `terrio_vect`, vector file path / URL, GeoJSON/WKT string, or any
#'   vector object accepted by [tr_vector()].
#' @param ext Optional extent: named numeric
#'   `c(xmin = , ymin = , xmax = , ymax = )`, `terra::ext()`, `sf::st_bbox()`,
#'   `terrio_bounds`, `terrio_rast`, or `terrio_vect`. When `ext` carries a CRS
#'   (`sf::st_bbox()`, `terrio_rast`, `terrio_vect`), its CRS is preserved
#'   automatically.
#' @param geometry Optional clipping polygon or multipolygon: WKT/GeoJSON
#'   string, or a single-feature `terrio_vect` (or object accepted by
#'   [tr_vector()]). GeoJSON defaults to `EPSG:4326`; WKT defaults to the
#'   CRS of `x`.
#' @param like Optional template: a `terrio_rast`, `terrio_vect`, raster or
#'   vector path/URL, GeoJSON/WKT string, or object accepted by [tr_vector()].
#'   Vector template polygons are unioned (non-polygonal features are skipped
#'   with a warning); raster templates use their bounds from metadata without
#'   reading pixels.
#' @param crs Optional CRS string for `ext` or `geometry`, transforming the
#'   clip region into the CRS of `x` (and overriding any embedded CRS in
#'   GeoJSON `geometry` text). Cannot be combined with `like`, and raises an
#'   error if a CRS-bearing `ext` or `geometry` object already carries a
#'   different CRS.
#' @param layer Optional input layer name when `x` has multiple layers.
#' @param like_layer Optional layer name in a vector `like` template.
#' @param like_where Optional OGR SQL `WHERE` filter for a vector `like`
#'   template. Mutually exclusive with `like_sql`.
#' @param like_sql Optional `SELECT` SQL query for a vector `like` template.
#'   Mutually exclusive with `like_where`.
#' @return An in-memory `terrio_vect` with clipped features, retained
#'   attributes, and the CRS of `x`.
#' @export
#' @examples
#' v <- tr_vector("POLYGON ((0 0, 10 0, 10 10, 0 10, 0 0))", crs = "EPSG:4326")
#' vc <- tr_clip_vector(v, ext = c(xmin = 2, ymin = 2, xmax = 8, ymax = 8))
#' tr_bounds(vc)
tr_clip_vector <- function(
    x,
    ext = NULL,
    geometry = NULL,
    like = NULL,
    crs = NULL,
    layer = NULL,
    like_layer = NULL,
    like_where = NULL,
    like_sql = NULL) {
  crs_str <- .scalar_str(crs, "crs", allow_null = TRUE)
  layer_str <- .scalar_str(layer, "layer", allow_null = TRUE)
  if (!is.null(layer) && !nzchar(trimws(layer_str))) {
    stop("`layer` must be `NULL` or a single non-empty character layer name.", call. = FALSE)
  }
  like_layer_str <- .scalar_str(like_layer, "like_layer", allow_null = TRUE)
  if (!is.null(like_layer) && !nzchar(trimws(like_layer_str))) {
    stop("`like_layer` must be `NULL` or a single non-empty character layer name.", call. = FALSE)
  }
  like_where_str <- .scalar_str(like_where, "like_where", allow_null = TRUE)
  like_sql_str <- .scalar_str(like_sql, "like_sql", allow_null = TRUE)

  if (((!is.null(ext)) + (!is.null(geometry)) + (!is.null(like))) != 1L) {
    stop("Provide exactly one of `ext`, `geometry`, or `like`.", call. = FALSE)
  }
  has_like_opts <- nzchar(trimws(like_layer_str)) || nzchar(trimws(like_where_str)) || nzchar(trimws(like_sql_str))
  if (is.null(like) && has_like_opts) {
    stop("`like_layer`, `like_where`, and `like_sql` require `like`.", call. = FALSE)
  }
  if (!is.null(like) && inherits(like, c("terrio_rast", "SpatRaster")) && has_like_opts) {
    stop("`like_layer`, `like_where`, and `like_sql` require a vector template.", call. = FALSE)
  }
  if (nzchar(trimws(like_where_str)) && nzchar(trimws(like_sql_str))) {
    stop("`like_where` and `like_sql` are mutually exclusive.", call. = FALSE)
  }
  if (!is.null(crs)) {
    if (!nzchar(trimws(crs_str))) {
      stop("`crs` must be `NULL` or a single non-empty CRS string.", call. = FALSE)
    }
    if (!is.null(like)) {
      stop("`crs` applies only to `ext` or `geometry`.", call. = FALSE)
    }
  }

  is_plain_str <- function(v) {
    !inherits(v, c("wk_vctr", "wk_rcrd")) &&
      is.character(v) && length(v) == 1L && !is.na(v) && nzchar(trimws(v))
  }

  ext_vec <- numeric()
  if (!is.null(ext)) {
    if (inherits(ext, "terrio_vect")) {
      ext_layers <- .vect_handle(ext)$layer_names()
      if (!.vect_layer_selected(ext) && length(ext_layers) > 1L) {
        stop(
          sprintf(
            "`ext` has %d layers (%s); select one with `tr_vector(ext, layer = ...)`.",
            length(ext_layers),
            paste(ext_layers, collapse = ", ")
          ),
          call. = FALSE
        )
      }
    }
    ext_vec <- .ext_internal(ext, "ext")
    ext_crs <- .extent_crs_str(ext)
    if (nzchar(ext_crs)) {
      if (is.null(crs)) {
        crs_str <- ext_crs
      } else {
        ext_ci <- tr_crs(ext_crs)
        given_ci <- tr_crs(crs_str)
        if (!.same_crs(ext_ci, given_ci) &&
            !(nzchar(ext_ci$wkt) && identical(ext_ci$wkt, given_ci$wkt))) {
          stop(
            "`ext` already carries a different CRS than `crs`; omit `crs` or transform `ext` first.",
            call. = FALSE
          )
        }
      }
    }
  }

  geom_text <- ""
  geom_h <- NULL
  if (!is.null(geometry)) {
    geom_path_candidate <- if (is_plain_str(geometry)) {
      if (startsWith(geometry, "~")) path.expand(geometry) else geometry
    } else {
      NULL
    }
    if (!is.null(geom_path_candidate) &&
        (startsWith(trimws(geom_path_candidate), "{") ||
         (!file.exists(geom_path_candidate) && !grepl("^(/vsi|https?://|s3://|gs://|az://)", geom_path_candidate)))) {
      geom_text <- geometry
    } else {
      geom_src <- if (!is.null(geom_path_candidate)) geom_path_candidate else geometry
      gv <- if (inherits(geom_src, "terrio_vect")) geom_src else tr_vector(geom_src)
      gv_layers <- .vect_handle(gv)$layer_names()
      if (!.vect_layer_selected(gv) && length(gv_layers) > 1L) {
        stop(
          sprintf(
            "`geometry` has %d layers (%s); select one with `tr_vector(geometry, layer = ...)`.",
            length(gv_layers),
            paste(gv_layers, collapse = ", ")
          ),
          call. = FALSE
        )
      }
      geom_h <- .vect_handle(gv)
    }
  }

  like_str <- ""
  like_vect_h <- NULL
  like_vect_active_only <- FALSE
  like_rast_h <- NULL
  if (!is.null(like)) {
    if (inherits(like, "terrio_rast")) {
      like_rast_h <- .rast_handle(like)
    } else if (is_plain_str(like)) {
      like_str <- if (startsWith(like, "~")) path.expand(like) else like
    } else {
      lv <- if (inherits(like, "terrio_vect")) like else tr_vector(like)
      like_vect_h <- .vect_handle(lv)
      like_vect_active_only <- .vect_layer_selected(lv)
    }
  }

  src_str <- ""
  src_h <- NULL
  if (is_plain_str(x)) {
    src_str <- if (startsWith(x, "~")) path.expand(x) else x
  } else {
    sv <- .resolve_single_vect_layer(x, layer, "x")
    src_h <- .vect_handle(sv)
    layer_str <- ""
  }

  on.exit({
    for (w in tr_take_warnings_impl()) {
      warning(w, call. = FALSE)
    }
  }, add = TRUE)
  h <- tr_clip_vector_impl(
    src_str,
    ext_vec,
    geom_text,
    like_str,
    like_vect_active_only,
    crs_str,
    layer_str,
    like_layer_str,
    like_where_str,
    like_sql_str,
    src_h,
    geom_h,
    like_vect_h,
    like_rast_h
  )
  .new_terrio_vect(h)
}

.extent_crs_str <- function(ext) {
  if (inherits(ext, c("terrio_rast", "terrio_vect"))) {
    ci <- tr_crs(ext)
    if (isTRUE(ci$is_empty)) return("")
    if (nzchar(ci$wkt)) return(ci$wkt)
    if (nzchar(ci$projjson)) return(ci$projjson)
    return(ci$proj4)
  }
  if (inherits(ext, "bbox")) {
    bb_crs <- attr(ext, "crs")
    if (is.list(bb_crs) && is.character(bb_crs$wkt) && length(bb_crs$wkt) == 1L &&
        !is.na(bb_crs$wkt) && nzchar(trimws(bb_crs$wkt))) {
      return(bb_crs$wkt)
    }
    if (requireNamespace("sf", quietly = TRUE)) {
      w <- sf::st_crs(ext)$wkt
      if (is.character(w) && length(w) == 1L && !is.na(w) && nzchar(trimws(w))) {
        return(w)
      }
    }
    if (is.list(bb_crs) && is.character(bb_crs$input) && length(bb_crs$input) == 1L &&
        !is.na(bb_crs$input) && nzchar(trimws(bb_crs$input))) {
      return(bb_crs$input)
    }
  }
  ""
}

#' Reproject and Resample a Raster (`terrio::ops::warp`)
#'
#' Reprojects, resamples, and aligns a `terrio_rast` to a target coordinate
#' reference system, pixel resolution, bounding extent, or output grid dimension
#' using pure-Rust `terrio-crs` (matching GDAL 3.13.3 transformations without
#' `libproj` or `libgdal`).
#'
#' @param x A `terrio_rast`.
#' @param dst_crs Target CRS string (`"EPSG:3857"`, WKT, PROJ, PROJJSON), or a
#'   template `terrio_rast` from which the CRS, `ext` and `size` are taken.
#' @param res Optional target resolution: one number for both axes, or named
#'   `c(x = , y = )`.
#' @param ext Optional target extent: a named numeric
#'   `c(xmin = , ymin = , xmax = , ymax = )`, `terra::ext()`, `sf::st_bbox()` or
#'   `terrio_bounds`, in the destination CRS. An `sf::st_bbox()`'s own CRS is not
#'   used.
#' @param size Optional output size in pixels, named
#'   `c(width = , height = )`.
#' @param ext_crs Optional CRS of `ext`, as `gdalwarp -te_srs` (default: the
#'   destination CRS).
#' @param resampling Resampling method, as in `gdal raster reproject`: `"near"`
#'   (default; `"nearest"` is also accepted), `"bilinear"`,
#'   `"cubic"`, `"cubicspline"`, `"lanczos"`, `"average"`, `"rms"`, `"mode"`,
#'   `"min"`, `"max"`, `"med"`, `"q1"`, `"q3"`, or `"sum"`.
#' @param target_aligned_pixels Logical; round the output extent to multiples of
#'   `res`.
#' @param src_crs Optional source CRS. It replaces the CRS `x` declares, as
#'   `gdalwarp -s_srs` does.
#' @param cutline Optional polygon vector (`terrio_vect`, `sf`, `SpatVector`,
#'   'wk' vector, WKT/GeoJSON string) outside of which pixels become nodata, as
#'   `gdalwarp -cutline` does. A raster with no nodata value keeps `0` there.
#' @param crop_to_cutline Logical; crop the output extent to the cutline, as
#'   `gdalwarp -crop_to_cutline` does. Needs `cutline`. With
#'   `cutline_all_touched = TRUE`, for a source neither reprojected nor rotated,
#'   the extent grows to the source's pixel edges, also with `res` (where
#'   `gdalwarp` takes multiples of `res`; add `target_aligned_pixels = TRUE` for
#'   those).
#' @param cutline_all_touched Logical; include every pixel touched by the
#'   cutline polygon, as `gdalwarp -wo CUTLINE_ALL_TOUCHED=TRUE`.
#' @param src_nodata,dst_nodata Source and output nodata: a number (one per
#'   band, or one for all) or `"none"`, as `gdalwarp -srcnodata` and
#'   `-dstnodata`. By default the source's declared nodata is used for both.
#' @param src_alpha Source alpha band handling: `NULL` or `"auto"` (default,
#'   uses the last band when tagged `"Alpha"`), `FALSE` / `0` / `"none"`
#'   (disable), `TRUE` / `"last"` (force last band as alpha), or a 1-based band
#'   index.
#' @param dst_alpha Destination alpha band handling: `NULL` or `"auto"`
#'   (default, mirrors a tagged source alpha band), `FALSE` / `0` / `"none"`
#'   (disable), `TRUE` / `"last"` (write/append an output alpha band), or a
#'   1-based band index.
#' @param datatype Output data type name (e.g. `"Float32"`), as `gdalwarp -ot`.
#' @param error_threshold Maximum error, in pixels, of the approximate
#'   transformer, as `gdalwarp -et` (default `0.125`; `0` is exact).
#' @param overview Source overview selection, as `gdalwarp -ovr`: `"AUTO"`
#'   (default), `"AUTO-n"`, `"NONE"` or a zero-based level.
#' @param kernel_version Optional GDAL resampling release to reproduce
#'   (`"3.12"` or `"3.13"`); `NULL` uses the configured `TERRIO_GDAL_COMPAT`
#'   option, else `"3.13"`.
#' @param grid_invariant Optional logical; `TRUE` keeps warped values
#'   independent of tiling/windows, `FALSE` selects GDAL's chunk-dependent
#'   sampling, and `NULL` (default) follows `TERRIO_WARP_GRID` / core default.
#' @param gcps Optional ground control points georeferencing `x` in place of its
#'   geotransform (in its CRS): a `data.frame` or numeric `matrix` with columns
#'   named `pixel`, `line`, `x`, `y` (and optional `z`, `id`, `info`), or an
#'   unnamed 4- or 5-column numeric matrix `(pixel, line, x, y[, z])`.
#' @param order Integer GCP polynomial order (`1L`, `2L`, or `3L`; `0L` picks
#'   GDAL's default), as `gdalwarp -order`.
#' @param gcp_method How GCPs georeference `x`: `"auto"` (default: homography
#'   from 4 or 5 GCPs, else polynomial), `"polynomial"`, `"tps"` (thin plate
#'   splines, as `gdalwarp -tps`), or `"homography"`.
#' @param rpc Optional rational polynomial coefficients georeferencing `x` in
#'   place of its geotransform (CRS defaults to `EPSG:4326` unless `src_crs`
#'   is set): `TRUE` to force reading RPCs from `x`'s file or sidecar (as
#'   `gdalwarp -rpc`), or a named list, named vector, or `"KEY=VALUE"` strings
#'   of GDAL `RPC` metadata items (numeric list/vector elements such as
#'   20-element `*_COEFF` vectors are formatted automatically).
#' @param transformer_options Optional named list, named vector, or `"KEY=VALUE"`
#'   character strings of transformer options (matching `gdalwarp -to`): the
#'   `RPC_*` ones, `ALLOW_BALLPARK`, `ONLY_BEST` and `PROMOTE_TO_3D`.
#'   Unsupported keys error.
#' @param warp_options Optional named list, named vector, or `"KEY=VALUE"`
#'   character strings of warp options (matching `gdalwarp -wo`):
#'   `SOURCE_EXTRA` (integer) and `SAMPLE_STEPS` (only `"ALL"` is accepted).
#'   Unsupported keys or values error.
#' @param init Optional `terrio_rast` holding initial values for the output
#'   grid; pixels no valid source pixel reaches keep those values. Passing
#'   `init` reads the whole source and `init` rasters into memory.
#' @param dst Optional output path. The result is written there and `tr_warp()`
#'   returns it opened lazily. Without `dst`, results larger than
#'   `getOption("terrio.warn_memory_bytes", 2 * 1024^3)` (2 GiB by default)
#'   emit a warning before computing pixels. Warped VRT output (`.vrt` or
#'   `format = "VRT"`) is supported for single-source path-backed rasters
#'   without `cutline`, `compress`, `tile_size`, `bigtiff`, `options`, or `init`;
#'   VRT output maps `"auto"` alpha handling to `"none"`.
#' @param format Output format name for `dst` (e.g. `"GTiff"`, `"COG"`);
#'   default from the file extension.
#' @param compress Output compression for `dst` (e.g. `"DEFLATE"`).
#' @param tile_size Output tile size in pixels for `dst`.
#' @param bigtiff Logical; write a BigTIFF to `dst`.
#' @param options Named list, named vector, or `"KEY=VALUE"` character strings
#'   of creation options for `dst`; names are case-insensitive and must be
#'   unique.
#' @param overwrite Logical; when `FALSE` (default), refuse to replace an
#'   existing file at `dst`.
#' @param copy_metadata Logical; copy the metadata items, band descriptions and
#'   units of `x` (default). `FALSE` leaves them out, as `gdalwarp -nomd`.
#' @return A warped `terrio_rast`: in memory, or opened lazily from `dst`.
#' @export
#' @examples
#' r <- tr_raster(matrix(runif(64), 8, 8), ext = c(xmin = -100, ymin = 18, xmax = -98, ymax = 20),
#'              crs = "EPSG:4326")
#' rw <- tr_warp(r, "EPSG:3857", resampling = "bilinear")
#' tr_crs(rw)$epsg
tr_warp <- function(
    x,
    dst_crs = NULL,
    res = NULL,
    ext = NULL,
    size = NULL,
    resampling = "near",
    target_aligned_pixels = FALSE,
    src_crs = NULL,
    cutline = NULL,
    crop_to_cutline = FALSE,
    cutline_all_touched = FALSE,
    ext_crs = NULL,
    src_nodata = NULL,
    dst_nodata = NULL,
    src_alpha = NULL,
    dst_alpha = NULL,
    datatype = NULL,
    error_threshold = 0.125,
    overview = NULL,
    kernel_version = NULL,
    grid_invariant = NULL,
    gcps = NULL,
    order = 0L,
    gcp_method = "auto",
    rpc = NULL,
    transformer_options = NULL,
    warp_options = NULL,
    init = NULL,
    dst = NULL,
    format = NULL,
    compress = NULL,
    tile_size = NULL,
    bigtiff = FALSE,
    options = NULL,
    overwrite = FALSE,
    copy_metadata = TRUE) {
  target_aligned_pixels <- .scalar_lgl(target_aligned_pixels, "target_aligned_pixels")
  crop_to_cutline <- .scalar_lgl(crop_to_cutline, "crop_to_cutline")
  cutline_all_touched <- .scalar_lgl(cutline_all_touched, "cutline_all_touched")
  bigtiff <- .scalar_lgl(bigtiff, "bigtiff")
  overwrite <- .scalar_lgl(overwrite, "overwrite")
  copy_metadata <- .scalar_lgl(copy_metadata, "copy_metadata")
  if (inherits(dst_crs, "terrio_rast")) {
    tmpl <- dst_crs
    dst_crs <- tr_crs(tmpl)$wkt
    if (is.null(ext)) ext <- tr_bounds(tmpl)
    if (is.null(size) && is.null(res)) {
      d <- dim(tmpl)
      size <- c(width = d[2L], height = d[1L])
    }
  }
  if (!is.null(res) && !is.null(size)) {
    stop("Specify either `res` or `size`, not both.", call. = FALSE)
  }
  if (target_aligned_pixels && is.null(res)) {
    stop("`target_aligned_pixels = TRUE` requires `res`.", call. = FALSE)
  }
  dst_str <- if (is.null(dst_crs)) "" else as.character(dst_crs)[1L]
  src_str <- if (is.null(src_crs)) "" else as.character(src_crs)[1L]
  res_vec <- if (is.null(res) || length(res) == 1L) as.double(res) else .named_pair(res, c("x", "y"), "res")
  if (length(res_vec) && (!all(is.finite(res_vec)) || any(res_vec <= 0))) {
    stop("`res` must be finite and strictly positive.", call. = FALSE)
  }
  ext_vec <- if (is.null(ext)) numeric() else .ext_internal(ext, "ext")
  if (length(ext_vec) == 4L && (ext_vec[2L] <= ext_vec[1L] || ext_vec[4L] <= ext_vec[3L])) {
    stop("`ext` must have positive width (`xmax > xmin`) and height (`ymax > ymin`).", call. = FALSE)
  }
  sz_vec <- if (is.null(size)) integer() else as.integer(.named_pair(size, c("width", "height"), "size"))

  opt_str <- function(v) if (is.null(v)) "" else as.character(v)[1L]
  nodata_str <- function(v, name) {
    if (is.null(v)) return("")
    if (is.character(v)) {
      if (length(v) != 1L || is.na(v)) stop(sprintf("`%s` must be a single non-missing string or numbers.", name), call. = FALSE)
      return(v)
    }
    if (!is.numeric(v) || !length(v) || any(is.na(v) & !is.nan(v))) {
      stop(sprintf("`%s` must be numbers or \"none\".", name), call. = FALSE)
    }
    vals <- ifelse(is.nan(v), "nan", format(v, digits = 17L, trim = TRUE, decimal.mark = "."))
    paste(vals, collapse = " ")
  }
  if (!is.numeric(error_threshold) || length(error_threshold) != 1L || !is.finite(error_threshold) || error_threshold < 0) {
    stop("`error_threshold` must be a single non-negative finite number.", call. = FALSE)
  }
  if (!is.null(dst) && (!is.character(dst) || length(dst) != 1L || is.na(dst) || !nzchar(dst))) {
    stop("`dst` must be a single non-missing, non-empty file path or `NULL`.", call. = FALSE)
  }
  if (!is.null(dst) && startsWith(dst, "~")) {
    dst <- path.expand(dst)
  }
  .check_dst_overwrite(dst, overwrite)
  alpha_str <- function(v, name) {
    if (is.null(v)) return("")
    if (is.logical(v)) {
      if (length(v) != 1L || is.na(v)) stop(sprintf("`%s` must be TRUE, FALSE, NULL, a string, or a band index.", name), call. = FALSE)
      return(if (isTRUE(v)) "last" else "none")
    }
    if (is.numeric(v)) {
      if (length(v) != 1L || !is.finite(v) || v < 0 || v > .Machine$integer.max || v != floor(v)) {
        stop(sprintf("`%s` must be a non-negative integer band index.", name), call. = FALSE)
      }
      return(as.character(as.integer(v)))
    }
    if (is.character(v) && length(v) == 1L && !is.na(v)) return(v)
    stop(sprintf("`%s` must be \"auto\", \"none\", \"last\", logical, or a 1-based band index.", name), call. = FALSE)
  }
  gi_int <- if (is.null(grid_invariant)) {
    -1L
  } else if (is.logical(grid_invariant) && length(grid_invariant) == 1L && !is.na(grid_invariant)) {
    if (isTRUE(grid_invariant)) 1L else 0L
  } else {
    stop("`grid_invariant` must be TRUE, FALSE, or NULL.", call. = FALSE)
  }
  if (!is.null(kernel_version) && (!is.character(kernel_version) || length(kernel_version) != 1L || is.na(kernel_version))) {
    stop("`kernel_version` must be \"3.12\", \"3.13\", or NULL.", call. = FALSE)
  }
  if (!is.null(init) && !inherits(init, "terrio_rast")) {
    stop("`init` must be a `terrio_rast` or NULL.", call. = FALSE)
  }
  to_kv <- .pack_write_options(transformer_options, "transformer_options")
  if (length(to_kv$keys)) {
    dem_idx <- which(toupper(to_kv$keys) == "RPC_DEM" & startsWith(to_kv$vals, "~"))
    if (length(dem_idx)) {
      to_kv$vals[dem_idx] <- path.expand(to_kv$vals[dem_idx])
    }
  }
  wo_kv <- .pack_write_options(warp_options, "warp_options")
  gcp_parsed <- .parse_warp_gcps(gcps)
  if (!is.numeric(order) || is.logical(order) || length(order) != 1L ||
      !is.finite(order) || order != floor(order) || order < 0 || order > 3) {
    stop("`order` must be a single integer in 0..3.", call. = FALSE)
  }
  order_int <- as.integer(order)
  gcp_method_str <- .scalar_str(gcp_method, "gcp_method")
  rpc_parsed <- .parse_warp_rpc(rpc)
  rast_path <- .env_field(x, "path")
  rast_stamp <- .env_field(x, "file_stamp")
  meta_path <- if (inherits(x, "terrio_rast") &&
      is.null(.env_field(x, "raw")) &&
      is.character(rast_path) && length(rast_path) == 1L && !is.na(rast_path) && nzchar(rast_path) &&
      (is.null(rast_stamp) || identical(rast_stamp, .file_stamp(rast_path)))) {
    rast_path
  } else {
    ""
  }
  init_h <- if (is.null(init)) NULL else .rast_handle(init)
  .check_tile_size(tile_size)
  co <- .pack_write_options(options, "options")
  keys <- co$keys
  vals <- co$vals
  cut_h <- if (is.null(cutline)) NULL else .vect_handle(if (inherits(cutline, "terrio_vect")) cutline else tr_vector(cutline))
  resamp_str <- as.character(resampling)[1L]
  ext_crs_str <- opt_str(ext_crs)
  src_nd_str <- nodata_str(src_nodata, "src_nodata")
  dst_nd_str <- nodata_str(dst_nodata, "dst_nodata")
  src_al_str <- alpha_str(src_alpha, "src_alpha")
  dst_al_str <- alpha_str(dst_alpha, "dst_alpha")
  dt_str <- opt_str(datatype)
  et_val <- as.double(error_threshold)
  ovr_str <- opt_str(overview)
  kv_str <- opt_str(kernel_version)
  fmt_str <- opt_str(format)
  cmp_str <- opt_str(compress)
  ts_int <- if (is.null(tile_size)) 0L else as.integer(tile_size)
  if (is.null(dst)) {
    if (nzchar(fmt_str) || nzchar(cmp_str) || ts_int > 0L || bigtiff || length(keys) > 0L) {
      stop("`format`, `compress`, `tile_size`, `bigtiff` and `options` apply when `dst` is given", call. = FALSE)
    }
    est_bytes <- .with_rast_io(x, function(rh) {
      tr_warp_planned_bytes_impl(
        rh,
        dst_str,
        src_str,
        res_vec,
        ext_vec,
        sz_vec,
        ext_crs_str,
        resamp_str,
        target_aligned_pixels,
        crop_to_cutline,
        cutline_all_touched,
        src_nd_str,
        dst_nd_str,
        src_al_str,
        dst_al_str,
        dt_str,
        et_val,
        ovr_str,
        kv_str,
        gi_int,
        to_kv$keys,
        to_kv$vals,
        wo_kv$keys,
        wo_kv$vals,
        gcp_parsed$pixel,
        gcp_parsed$line,
        gcp_parsed$x,
        gcp_parsed$y,
        gcp_parsed$z,
        gcp_parsed$id,
        gcp_parsed$info,
        order_int,
        gcp_method_str,
        rpc_parsed$force_file,
        rpc_parsed$keys,
        rpc_parsed$vals,
        meta_path,
        !is.null(init_h),
        cut_h
      )
    })
    .warn_large_in_memory(est_bytes, "tr_warp()")
  }
  h <- .with_rast_io(x, function(rh) {
    tr_warp_impl(
      rh,
      dst_str,
      src_str,
      res_vec,
      ext_vec,
      sz_vec,
      ext_crs_str,
      resamp_str,
      target_aligned_pixels,
      crop_to_cutline,
      cutline_all_touched,
      src_nd_str,
      dst_nd_str,
      src_al_str,
      dst_al_str,
      dt_str,
      et_val,
      ovr_str,
      kv_str,
      gi_int,
      to_kv$keys,
      to_kv$vals,
      wo_kv$keys,
      wo_kv$vals,
      gcp_parsed$pixel,
      gcp_parsed$line,
      gcp_parsed$x,
      gcp_parsed$y,
      gcp_parsed$z,
      gcp_parsed$id,
      gcp_parsed$info,
      order_int,
      gcp_method_str,
      rpc_parsed$force_file,
      rpc_parsed$keys,
      rpc_parsed$vals,
      meta_path,
      opt_str(dst),
      fmt_str,
      cmp_str,
      ts_int,
      bigtiff,
      copy_metadata,
      keys,
      vals,
      cut_h,
      init_h
    )
  })
  .wrap_dst_rast(h, dst)
}

.parse_warp_gcps <- function(gcps) {
  empty <- list(
    pixel = numeric(),
    line = numeric(),
    x = numeric(),
    y = numeric(),
    z = numeric(),
    id = character(),
    info = character()
  )
  if (is.null(gcps)) {
    return(empty)
  }
  is_df <- is.data.frame(gcps)
  if (!is_df && !(is.matrix(gcps) && is.numeric(gcps))) {
    stop("`gcps` must be a `data.frame` or numeric `matrix`.", call. = FALSE)
  }
  nr <- nrow(gcps)
  if (nr < 1L) {
    stop("`gcps` must contain at least one ground control point.", call. = FALSE)
  }
  nms <- colnames(gcps)
  if (is.null(nms)) {
    if (is_df || !(ncol(gcps) %in% c(4L, 5L))) {
      stop("`gcps` needs columns named `pixel`, `line`, `x`, `y`; only an unnamed 4- or 5-column matrix is read by position.", call. = FALSE)
    }
    px <- as.double(gcps[, 1L])
    ln <- as.double(gcps[, 2L])
    xv <- as.double(gcps[, 3L])
    yv <- as.double(gcps[, 4L])
    zv <- if (ncol(gcps) == 5L) as.double(gcps[, 5L]) else rep(0, nr)
    idv <- character(nr)
    infov <- character(nr)
  } else {
    req <- c("pixel", "line", "x", "y")
    if (!all(req %in% nms)) {
      stop("`gcps` must have columns named `pixel`, `line`, `x`, and `y`.", call. = FALSE)
    }
    if (any(vapply(req, function(k) sum(nms == k) != 1L, logical(1L)))) {
      stop("`gcps` must have unique `pixel`, `line`, `x`, and `y` column names.", call. = FALSE)
    }
    get_col <- function(col) {
      v <- if (is_df) gcps[[col]] else gcps[, col, drop = TRUE]
      if (!is.numeric(v) || is.logical(v)) {
        stop(sprintf("`gcps` column `%s` must be numeric.", col), call. = FALSE)
      }
      as.double(v)
    }
    px <- get_col("pixel")
    ln <- get_col("line")
    xv <- get_col("x")
    yv <- get_col("y")
    zv <- if ("z" %in% nms) get_col("z") else rep(0, nr)
    idv <- if ("id" %in% nms) as.character(if (is_df) gcps[["id"]] else gcps[, "id", drop = TRUE]) else character(nr)
    infov <- if ("info" %in% nms) as.character(if (is_df) gcps[["info"]] else gcps[, "info", drop = TRUE]) else character(nr)
    idv[is.na(idv)] <- ""
    infov[is.na(infov)] <- ""
  }
  if (any(!is.finite(px)) || any(!is.finite(ln)) || any(!is.finite(xv)) || any(!is.finite(yv)) || any(!is.finite(zv))) {
    stop("`gcps` coordinates (`pixel`, `line`, `x`, `y`, `z`) must be finite numbers.", call. = FALSE)
  }
  list(pixel = px, line = ln, x = xv, y = yv, z = zv, id = idv, info = infov)
}

.parse_warp_rpc <- function(rpc) {
  if (is.null(rpc) || isFALSE(rpc)) {
    return(list(force_file = FALSE, keys = character(), vals = character()))
  }
  if (isTRUE(rpc)) {
    return(list(force_file = TRUE, keys = character(), vals = character()))
  }
  if (is.logical(rpc)) {
    stop("`rpc` must be `NULL`, `TRUE`, `FALSE`, or a non-empty named list/vector of RPC metadata.", call. = FALSE)
  }
  if (!length(rpc)) {
    stop("`rpc` metadata cannot be empty.", call. = FALSE)
  }
  if (is.list(rpc) && !is.data.frame(rpc)) {
    rpc <- lapply(rpc, function(v) {
      if (is.numeric(v) && !is.logical(v) && length(v) >= 1L) {
        if (any(!is.finite(v))) stop("`rpc` numeric values must be finite.", call. = FALSE)
        return(paste(format(as.double(v), digits = 17L, trim = TRUE, decimal.mark = "."), collapse = " "))
      }
      v
    })
  } else if (is.numeric(rpc) && !is.logical(rpc)) {
    if (any(!is.finite(rpc))) stop("`rpc` numeric values must be finite.", call. = FALSE)
    nms <- names(rpc)
    rpc <- format(as.double(rpc), digits = 17L, trim = TRUE, decimal.mark = ".")
    names(rpc) <- nms
  }
  kv <- .pack_write_options(rpc, "rpc")
  list(force_file = FALSE, keys = kv$keys, vals = kv$vals)
}

#' Mosaic Multiple Rasters into One Raster or Virtual Mosaic (VRT)
#'
#' Mosaics two or more (or one) rasters into a single `terrio_rast`
#' (`terrio::ops::mosaic`, matching `terrio mosaic`, GDAL 3.13.3 `gdalbuildvrt`,
#' and Python's `terrio.mosaic()`). For materialized mosaics, sources in
#' different known CRSs are reprojected into `dst_crs` (or into the first
#' source's CRS when known); if `dst_crs` is omitted and the first source's CRS
#' is unknown, coordinates are used as supplied and the output CRS stays
#' unknown. A virtual mosaic (VRT) cannot reproject its sources.
#'
#' @details
#' When `dst` ends with `".vrt"` (or `format = "VRT"`), `tr_mosaic()` reads
#' only source headers when the source reader supports lazy header inspection
#' (formats read eagerly load the source to obtain its header), writes a local
#' virtual mosaic VRT referencing the sources (which must be file paths/URLs or
#' unmodified path-backed `terrio_rast`s in compatible CRSs; if in-session
#' `tr_assign_crs()` or `names<-` changes were applied, pass the original path
#' or write a materialized mosaic), and returns it opened lazily. When `dst` is
#' a lossless `.tif`/`.tiff` GeoTIFF or COG and all sources are path-backed,
#' pixels are streamed in row strips when sources are pixel-aligned or support
#' compatible windowed resampling, no reprojection (`dst_crs`) or source
#' overwrite is needed, and any existing `dst` can be replaced atomically (for
#' example, not hard-linked); otherwise sources are read whole.
#'
#' @param x A non-empty `list` of `terrio_rast` objects (or objects accepted by
#'   [tr_raster()]) and/or raster paths/URLs, a character vector of raster
#'   paths/URLs, or a single `terrio_rast`.
#' @param dst Optional output path. When given, the mosaic is written there and
#'   returned opened lazily (including `.vrt` virtual mosaics).
#' @param resolution Resolution rule when `res` is `NULL`: `"average"`
#'   (default), `"highest"`, or `"lowest"`.
#' @param res Optional explicit output pixel size: one positive number or
#'   named `c(x = , y = )`, overriding `resolution`.
#' @param ext Optional target extent: named numeric
#'   `c(xmin = , ymin = , xmax = , ymax = )`, `terra::ext()`, `sf::st_bbox()`,
#'   `terrio_bounds`, `terrio_rast`, or `terrio_vect`. When `ext` carries a CRS
#'   (`sf::st_bbox()`, `terrio_rast`, `terrio_vect`), it must match the output
#'   mosaic's CRS.
#' @param target_aligned_pixels Logical; align `ext` to multiples of the output
#'   resolution.
#' @param separate Logical; place each source into its own band instead of
#'   compositing overlapping sources.
#' @param bands Optional integer vector of 1-based source band indices.
#' @param nodata,src_nodata,dst_nodata Source and output nodata values: numbers
#'   or `"none"`. `src_nodata` and `dst_nodata` fall back to `nodata`, then to
#'   the source bands' declared nodata values.
#' @param resampling Resampling method when sources are resampled or
#'   reprojected (default `"near"`).
#' @param dst_crs Optional output CRS string. When omitted, defaults to the
#'   first source's CRS (if the first source's CRS is unknown, coordinates are
#'   used as supplied without reprojection and the output CRS remains unknown).
#' @param format Output format name for `dst` (e.g. `"GTiff"`, `"COG"`,
#'   `"VRT"`).
#' @param compress Output compression for `dst` (e.g. `"DEFLATE"`).
#' @param tile_size Output tile size in pixels for `dst`.
#' @param bigtiff Logical; write a BigTIFF to `dst`.
#' @param options Named list, named vector, or `"KEY=VALUE"` character strings
#'   of creation options for `dst`.
#' @param overwrite Logical; when `FALSE` (default), refuse to replace an
#'   existing file at `dst`.
#' @return A `terrio_rast`: in memory when `dst` is `NULL`, or opened lazily
#'   from `dst`.
#' @export
#' @examples
#' r1 <- tr_raster(matrix(1, 2, 2), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:32610")
#' r2 <- tr_raster(matrix(2, 2, 2), ext = c(xmin = 2, ymin = 0, xmax = 4, ymax = 2), crs = "EPSG:32610")
#' m <- tr_mosaic(list(r1, r2))
#' dim(m)
tr_mosaic <- function(
    x,
    dst = NULL,
    resolution = c("average", "highest", "lowest"),
    res = NULL,
    ext = NULL,
    target_aligned_pixels = FALSE,
    separate = FALSE,
    bands = NULL,
    nodata = NULL,
    src_nodata = NULL,
    dst_nodata = NULL,
    resampling = "near",
    dst_crs = NULL,
    format = NULL,
    compress = NULL,
    tile_size = NULL,
    bigtiff = FALSE,
    options = NULL,
    overwrite = FALSE) {
  target_aligned_pixels <- .scalar_lgl(target_aligned_pixels, "target_aligned_pixels")
  separate <- .scalar_lgl(separate, "separate")
  bigtiff <- .scalar_lgl(bigtiff, "bigtiff")
  overwrite <- .scalar_lgl(overwrite, "overwrite")
  if (!is.null(dst)) {
    if (!is.character(dst) || length(dst) != 1L || is.na(dst) || !nzchar(trimws(dst))) {
      stop("`dst` must be a single non-missing, non-empty file path or `NULL`.", call. = FALSE)
    }
    if (startsWith(dst, "~")) {
      dst <- path.expand(dst)
    }
  }
  .check_tile_size(tile_size)
  co <- .pack_write_options(options, "options")
  resamp_str <- .scalar_str(resampling, "resampling")
  dst_crs_str <- .scalar_str(dst_crs, "dst_crs", allow_null = TRUE)
  if (!is.null(dst_crs) && !nzchar(trimws(dst_crs_str))) {
    stop("`dst_crs` must be `NULL` or a single non-empty CRS string.", call. = FALSE)
  }
  fmt_str <- .scalar_str(format, "format", allow_null = TRUE)
  cmp_str <- .scalar_str(compress, "compress", allow_null = TRUE)
  ts_int <- if (is.null(tile_size)) 0L else as.integer(tile_size)
  if (is.null(dst) && (nzchar(fmt_str) || nzchar(cmp_str) || ts_int > 0L || bigtiff || length(co$keys) > 0L)) {
    stop("`format`, `compress`, `tile_size`, `bigtiff` and `options` apply when `dst` is given.", call. = FALSE)
  }
  .check_dst_overwrite(dst, overwrite)
  resolution <- if (missing(resolution) || identical(resolution, c("average", "highest", "lowest"))) {
    "average"
  } else {
    tolower(trimws(.scalar_str(resolution, "resolution")))
  }
  if (!resolution %in% c("average", "highest", "lowest")) {
    stop("`resolution` must be `\"average\"`, `\"highest\"`, or `\"lowest\"`.", call. = FALSE)
  }
  res_vec <- if (is.null(res) || length(res) == 1L) {
    if (!is.null(res) && (!is.numeric(res) || is.logical(res))) {
      stop("`res` must be numeric (`NULL`, one positive number, or named `c(x = , y = )`).", call. = FALSE)
    }
    as.double(res)
  } else {
    .named_pair(res, c("x", "y"), "res")
  }
  if (length(res_vec) && (!all(is.finite(res_vec)) || any(res_vec <= 0))) {
    stop("`res` must be finite and strictly positive.", call. = FALSE)
  }
  ext_vec <- numeric()
  ext_crs_str <- ""
  if (!is.null(ext)) {
    if (inherits(ext, "terrio_vect")) {
      ext_layers <- .vect_handle(ext)$layer_names()
      if (!.vect_layer_selected(ext) && length(ext_layers) > 1L) {
        stop(
          sprintf(
            "`ext` has %d layers (%s); select one with `tr_vector(ext, layer = ...)`.",
            length(ext_layers),
            paste(ext_layers, collapse = ", ")
          ),
          call. = FALSE
        )
      }
    }
    ext_vec <- .ext_internal(ext, "ext")
    if (length(ext_vec) == 4L && (ext_vec[2L] <= ext_vec[1L] || ext_vec[4L] <= ext_vec[3L])) {
      stop("`ext` must have positive width (`xmax > xmin`) and height (`ymax > ymin`).", call. = FALSE)
    }
    ext_crs_str <- .extent_crs_str(ext)
  }
  band_vec <- if (is.null(bands)) {
    integer()
  } else {
    if (!is.numeric(bands) || is.logical(bands) || !length(bands) ||
        any(!is.finite(bands)) || any(bands != floor(bands)) || any(bands < 1) ||
        any(bands > .Machine$integer.max)) {
      stop("`bands` must contain 1-based positive integers.", call. = FALSE)
    }
    as.integer(bands)
  }
  nodata_str <- function(v, name) {
    if (is.null(v)) return("")
    if (is.character(v)) {
      if (length(v) != 1L || is.na(v)) stop(sprintf("`%s` must be a single non-missing string or numbers.", name), call. = FALSE)
      return(v)
    }
    if (!is.numeric(v) || is.logical(v) || !length(v) || any(is.na(v) & !is.nan(v))) {
      stop(sprintf("`%s` must be numbers or \"none\".", name), call. = FALSE)
    }
    vals <- ifelse(is.nan(v), "nan", format(v, digits = 17L, trim = TRUE, decimal.mark = "."))
    paste(vals, collapse = " ")
  }
  nd_str <- nodata_str(nodata, "nodata")
  src_nd_str <- nodata_str(src_nodata, "src_nodata")
  dst_nd_str <- nodata_str(dst_nodata, "dst_nodata")
  dst_str <- if (is.null(dst)) "" else as.character(dst)[1L]

  items <- if (inherits(x, "terrio_rast")) {
    list(x)
  } else if (is.character(x)) {
    if (!length(x) || anyNA(x) || any(!nzchar(trimws(x)))) {
      stop("`x` must contain non-empty raster paths or URLs.", call. = FALSE)
    }
    as.list(x)
  } else if (is.list(x) && !is.data.frame(x)) {
    if (!length(x)) {
      stop("`x` must contain at least one source raster.", call. = FALSE)
    }
    for (el in x) {
      if (is.null(el) || (is.character(el) && (length(el) != 1L || is.na(el) || !nzchar(trimws(el))))) {
        stop("`x` elements must be non-empty raster paths/URLs or raster objects.", call. = FALSE)
      }
    }
    x
  } else {
    stop("`x` must be a non-empty `list` of rasters/paths or a character vector of paths.", call. = FALSE)
  }

  plan <- TrMosaicPlan$new()
  for (el in items) {
    if (is.character(el)) {
      plan$add_path(if (startsWith(el, "~")) path.expand(el) else el)
    } else {
      r <- if (inherits(el, "terrio_rast")) el else tr_raster(el)
      allow_path <- is.null(.env_field(r, "crs_override")) && is.null(.env_field(r, "names_override"))
      plan$add_rast(.rast_handle(r), allow_path)
    }
  }

  on.exit({
    for (w in tr_take_warnings_impl()) {
      warning(w, call. = FALSE)
    }
  }, add = TRUE)
  h <- plan$run(
    dst_str,
    resolution,
    res_vec,
    ext_vec,
    ext_crs_str,
    target_aligned_pixels,
    separate,
    band_vec,
    nd_str,
    src_nd_str,
    dst_nd_str,
    resamp_str,
    dst_crs_str,
    fmt_str,
    cmp_str,
    ts_int,
    bigtiff,
    co$keys,
    co$vals
  )
  .wrap_dst_rast(h, dst)
}

#' Transform Point Coordinates Between Coordinate Reference Systems
#'
#' Transforms coordinates from `src_crs` to `dst_crs`, as Python's
#' `terrio.transform_points()` does.
#'
#' @param x A matrix or `data.frame` with columns named `x` and `y` (and optional
#'   numeric `z`; non-numeric `z` columns in a `data.frame` and other columns are
#'   kept unchanged), an unnamed 2- or 3-column numeric matrix read as `(x, y)`
#'   or `(x, y, z)`, or a length-2 or length-3 numeric vector.
#' @param src_crs,dst_crs Source and destination CRS strings (`"EPSG:4326"`,
#'   WKT, PROJ, PROJJSON).
#' @param src_epoch,dst_epoch Optional decimal-year coordinate epochs for dynamic
#'   CRSs (e.g. `2020.0`).
#' @param allow_ballpark Optional logical; `FALSE` refuses ballpark datum
#'   operations that lack accuracy information.
#' @param only_best Logical; when `TRUE`, refuse fallback operations when a
#'   higher-accuracy transformation requires an unavailable grid.
#' @param promote_to_3d Logical; when `TRUE`, promote 2D CRSs to 3D so geoid or
#'   ellipsoid height shifts apply.
#' @return `x` with its `x`, `y` (and `z`, when present) columns transformed: a
#'   `data.frame` for a `data.frame`, a matrix with the same columns in the same
#'   order for a named matrix, and otherwise a 2- or 3-column numeric matrix
#'   with columns `"x"`, `"y"` (and `"z"`).
#' @export
#' @examples
#' tr_transform_points(c(x = -99.1332, y = 19.4326), src_crs = "EPSG:4326", dst_crs = "EPSG:3857")
tr_transform_points <- function(
    x,
    src_crs,
    dst_crs,
    src_epoch = NULL,
    dst_epoch = NULL,
    allow_ballpark = NULL,
    only_best = FALSE,
    promote_to_3d = FALSE) {
  src_crs <- .scalar_str(src_crs, "src_crs")
  dst_crs <- .scalar_str(dst_crs, "dst_crs")
  epoch_num <- function(v, arg) {
    if (is.null(v)) return(NaN)
    if (!is.numeric(v) || length(v) != 1L || !is.finite(v)) {
      stop(sprintf("`%s` must be a single finite numeric coordinate epoch or `NULL`.", arg), call. = FALSE)
    }
    as.double(v)
  }
  src_ep <- epoch_num(src_epoch, "src_epoch")
  dst_ep <- epoch_num(dst_epoch, "dst_epoch")
  ab_int <- if (is.null(allow_ballpark)) -1L else as.integer(.scalar_lgl(allow_ballpark, "allow_ballpark"))
  only_best <- .scalar_lgl(only_best, "only_best")
  promote_to_3d <- .scalar_lgl(promote_to_3d, "promote_to_3d")

  xy <- x
  is_df <- is.data.frame(xy)
  from_vector <- is.numeric(xy) && is.null(dim(xy))
  if (from_vector && length(xy) %in% c(2L, 3L)) {
    nv <- names(xy)
    xy <- matrix(xy, nrow = 1L, ncol = length(xy), dimnames = if (!is.null(nv)) list(NULL, nv) else NULL)
  }
  if (!is_df && !(is.matrix(xy) && is.numeric(xy) && ncol(xy) >= 2L)) {
    stop("`x` must be a matrix, data.frame, or length-2 / length-3 numeric vector.", call. = FALSE)
  }
  nms <- colnames(xy)
  if (is.null(nms) && !is_df && ncol(xy) %in% c(2L, 3L)) {
    xy_cols <- c(1L, 2L)
    z_col <- if (ncol(xy) == 3L) 3L else NA_integer_
  } else if (!is.null(nms) && all(c("x", "y") %in% nms)) {
    if (from_vector && ncol(xy) == 3L && !("z" %in% nms)) {
      stop("`x` needs names `x`, `y`, and `z`.", call. = FALSE)
    }
    xy_cols <- c(match("x", nms), match("y", nms))
    z_col <- match("z", nms)
    if (is_df && !is.na(z_col) && !is.numeric(xy[[z_col]])) {
      z_col <- NA_integer_
    }
  } else {
    stop(
      "`x` needs columns named `x` and `y`; only an unnamed 2- or 3-column matrix is read by position.",
      call. = FALSE
    )
  }
  xs <- .coord_double(xy[, xy_cols[1L], drop = TRUE])
  ys <- .coord_double(xy[, xy_cols[2L], drop = TRUE])
  has_z <- !is.na(z_col)
  zs <- if (has_z) .coord_double(xy[, z_col, drop = TRUE]) else numeric()
  out <- tr_project_xy_impl(xs, ys, zs, has_z, src_crs, dst_crs, src_ep, dst_ep, ab_int, only_best, promote_to_3d)
  if (is_df) {
    res_df <- xy
    res_df[[xy_cols[1L]]] <- out$x
    res_df[[xy_cols[2L]]] <- out$y
    if (!is.na(z_col)) {
      res_df[[z_col]] <- out$z
    }
    return(res_df)
  }
  if (!is.null(nms) && !from_vector) {
    res_mat <- xy
    res_mat[, xy_cols[1L]] <- out$x
    res_mat[, xy_cols[2L]] <- out$y
    if (!is.na(z_col)) {
      res_mat[, z_col] <- out$z
    }
    return(res_mat)
  }
  if (is.na(z_col)) cbind(x = out$x, y = out$y) else cbind(x = out$x, y = out$y, z = out$z)
}

#' Zonal Statistics
#'
#' Summarizes bands of one or more rasters over polygon zones, as `terrio
#' zonal-stats` and Python's `terrio.zonal_stats()` do. By default a pixel
#' belongs to a zone when its center is inside the polygon (GDAL's rule); see
#' `all_touched` and `fractional`. Rasters are read lazily, by block.
#'
#' @param x Polygon zones (`terrio_vect`, `sf`, `SpatVector`, 'wk' vector, or WKT/GeoJSON
#'   string).
#' @param y A `terrio_rast`, or a list of them.
#' @param bands Integer vector of band numbers (from 1) to summarize in each
#'   raster. `NULL` (default) summarizes all bands.
#' @param prefixes Character vector with one field prefix per raster. `NULL`
#'   (default) is `"raster1"`, `"raster2"`, ... Fields are named
#'   `PREFIX_bN_STATISTIC`, for example `raster1_b1_mean`.
#' @param stats Character vector of statistics: `"count"`, `"min"`, `"max"`,
#'   `"mean"`, `"sum"`, `"stddev"` (population), `"variance"`, `"cv"`,
#'   `"median"`, `"quantile_P"` (P from 0 to 100), `"mode"`, `"minority"`,
#'   `"variety"`, `"valid_fraction"` (the share of the zone covered by valid
#'   pixels), `"frac_V"` (the share of the zone equal to the value V, such as
#'   `"frac_41"`), and with `weights`, `"weighted_mean"`, `"weighted_sum"` and
#'   `"weighted_stddev"`. `NULL` (default) is count, min, max, mean, sum and
#'   stddev.
#' @param all_touched Logical; include every pixel the polygon touches.
#' @param dst_crs Optional CRS (`"EPSG:4326"`, WKT, PROJ or PROJJSON) to
#'   reproject the output geometries to after the analysis.
#' @param decimal_places Optional non-negative integer; round the new statistic
#'   fields to this many decimals.
#' @param layer Optional name of the layer of `x` to use. Multi-layer inputs
#'   error unless `layer` is given or a layer was already selected with
#'   `tr_vector(x, layer = ...)`.
#' @param fractional Logical; weight pixels by the fraction of the cell the
#'   polygon covers. Cannot be combined with `all_touched`.
#' @param weights Optional `terrio_rast` of per-pixel weights on the same grid
#'   as `y`, for the weighted statistics. Ignored when no weighted statistic is
#'   requested.
#' @param weight_band Band of `weights` to use (from 1).
#' @return A `terrio_vect`: the zones with one field per raster, band and
#'   statistic, named as core names them.
#' @export
#' @examples
#' r <- tr_raster(matrix(seq_len(16), 4, 4, byrow = TRUE),
#'              ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:4326")
#' z <- tr_vector("POLYGON ((0.5 0.5, 3.5 0.5, 3.5 3.5, 0.5 3.5, 0.5 0.5))",
#'              crs = "EPSG:4326")
#' as.data.frame(tr_zonal_stats(
#'   z, r, stats = c("mean", "min", "max", "quantile_50"), fractional = TRUE
#' ))
tr_zonal_stats <- function(
    x,
    y,
    bands = NULL,
    prefixes = NULL,
    stats = NULL,
    all_touched = FALSE,
    dst_crs = NULL,
    decimal_places = NULL,
    layer = NULL,
    fractional = FALSE,
    weights = NULL,
    weight_band = 1L) {
  all_touched <- .scalar_lgl(all_touched, "all_touched")
  fractional <- .scalar_lgl(fractional, "fractional")
  zones <- .resolve_single_vect_layer(x, layer, "x")
  rasters <- y
  if (inherits(rasters, "terrio_rast")) rasters <- list(rasters)
  if (!is.list(rasters) || length(rasters) == 0L || !all(vapply(rasters, inherits, logical(1), "terrio_rast"))) {
    stop("`y` must be a `terrio_rast` or a list of them.", call. = FALSE)
  }
  user_bands <- bands
  if (!is.null(user_bands)) {
    if (!is.numeric(user_bands) || length(user_bands) == 0L || anyNA(user_bands) || any(!is.finite(user_bands)) ||
        any(user_bands != floor(user_bands)) || any(user_bands < 1) || any(user_bands > .Machine$integer.max)) {
      stop("`bands` must be integers >= 1.", call. = FALSE)
    }
    user_bands <- as.integer(user_bands)
    if (anyDuplicated(user_bands)) {
      stop("`bands` must be unique.", call. = FALSE)
    }
  }
  prefixes <- if (is.null(prefixes)) paste0("raster", seq_along(rasters)) else as.character(prefixes)
  if (length(prefixes) != length(rasters)) {
    stop("give one prefix per raster, or omit prefixes", call. = FALSE)
  }
  if (anyNA(prefixes) || any(!nzchar(trimws(prefixes)))) {
    stop("`prefixes` must be non-empty, non-missing strings.", call. = FALSE)
  }
  if (anyDuplicated(prefixes)) {
    stop("`prefixes` must be unique.", call. = FALSE)
  }
  if (!is.null(decimal_places) && (!is.numeric(decimal_places) || length(decimal_places) != 1L || !is.finite(decimal_places) || decimal_places < 0 || decimal_places > 15 || decimal_places != floor(decimal_places))) {
    stop("`decimal_places` must be an integer between 0 and 15.", call. = FALSE)
  }
  if (!is.numeric(weight_band) || length(weight_band) != 1L || !is.finite(weight_band) || weight_band < 1 || weight_band > .Machine$integer.max || weight_band != floor(weight_band)) {
    stop("`weight_band` must be an integer >= 1.", call. = FALSE)
  }
  plan <- TrZonalPlan$new()
  for (i in seq_along(rasters)) {
    b <- if (is.null(user_bands)) seq_len(dim(rasters[[i]])[3L]) else user_bands
    plan$add(.rast_handle(rasters[[i]]), b, prefixes[[i]])
  }
  wh <- if (is.null(weights)) NULL else .rast_handle(weights)
  h <- plan$run(
    .vect_handle(zones),
    # Empty string tells Rust to use the handle's active layer selected above.
    "",
    if (is.null(stats)) character() else as.character(stats),
    all_touched,
    if (is.null(dst_crs)) "" else as.character(dst_crs)[1L],
    if (is.null(decimal_places)) -1L else as.integer(decimal_places),
    fractional,
    as.integer(weight_band)[1L],
    wh
  )
  .new_terrio_vect(h)
}


#' Digital Elevation Model (DEM) Terrain Derivatives
#'
#' Computes terrain products of a `terrio_rast` as `gdaldem` does
#' (`"hillshade"`, `"slope"`, `"aspect"`, `"TRI"`, `"TPI"`, `"roughness"`,
#' `"color-relief"`). As in GDAL, cells at the raster edge and next to nodata
#' are nodata unless `compute_edges = TRUE`. With `dst`, GeoTIFF output is
#' read and written a strip of rows at a time, and the written file is returned
#' opened lazily. For a non-GeoTIFF `dst` (that does not overwrite the input),
#' the input is read in strips and the writer holds the output whole. Without
#' `dst`, a lazy input's selected band is read in strips while the output
#' raster is held in memory (an eager input is already in memory), and results
#' larger than `getOption("terrio.warn_memory_bytes", 2 * 1024^3)` (2 GiB by
#' default) emit a warning before computing pixels.
#'
#' @param x A `terrio_rast`.
#' @param processing Required. Terrain product: `"hillshade"`, `"slope"`,
#'   `"aspect"`, `"TRI"`, `"TPI"`, `"roughness"`, or `"color-relief"`.
#' @param dst Optional output path; the format is taken from `format` or the
#'   extension. A VRT output is not supported. Without `dst`, results larger
#'   than `getOption("terrio.warn_memory_bytes", 2 * 1024^3)` (2 GiB by
#'   default) emit a warning before computing pixels.
#' @param color_file Path of a `gdaldem` color text file; needed by, and only
#'   allowed with, `"color-relief"`.
#' @param band 1-based band index (default `1L`).
#' @param z Vertical exaggeration factor (default `1`).
#' @param scale Optional horizontal-to-vertical unit ratio (e.g. `111120` for
#'   geographic degrees vs. elevation in meters).
#' @param xscale,yscale Optional horizontal-to-vertical ratios for each axis.
#' @param azimuth,altitude Illumination azimuth (default `315`) and altitude
#'   angle in degrees (default `45`) for `"hillshade"`. `azimuth` excludes
#'   `multidirectional`; `altitude` excludes `igor`.
#' @param combined,multidirectional,igor Logical; hillshade variants (at most
#'   one may be `TRUE`).
#' @param alg Optional formula, as `gdaldem -alg`: `"Horn"` (default) or
#'   `"ZevenbergenThorne"` for hillshade, slope and aspect; `"Riley"` (default)
#'   or `"Wilson"` for TRI.
#' @param percent Logical; express slope as percent rather than degrees.
#' @param trigonometric Logical; as `gdaldem -trigonometric` for aspect.
#' @param zero_for_flat Logical; as `gdaldem -zero_for_flat` for aspect.
#' @param compute_edges Logical; also compute cells at the raster edge and next
#'   to nodata (default `FALSE`, as in GDAL).
#' @param alpha Logical; add an alpha band to a color-relief result.
#' @param exact_color_entry,nearest_color_entry Logical; color-relief
#'   selection as `gdaldem -exact_color_entry` and `-nearest_color_entry`
#'   (they exclude each other).
#' @param format Output format name for `dst` (e.g. `"GTiff"`, `"COG"`);
#'   default from the file extension.
#' @param compress Output compression for `dst` (e.g. `"DEFLATE"`).
#' @param tile_size Output tile size in pixels for `dst`.
#' @param bigtiff Logical; write a BigTIFF to `dst`.
#' @param options Named list, named vector, or `"KEY=VALUE"` character strings
#'   of creation options for `dst`; names are case-insensitive and must be
#'   unique.
#' @param overwrite Logical; when `FALSE` (default), refuse to replace an
#'   existing file at `dst`.
#' @param kernel_version GDAL version whose terrain kernel to follow
#'   (default `"3.12"`).
#' @param max_memory_mib Memory budget in MiB for the strips read when
#'   writing to `dst`; only valid with `dst`.
#' @return A `terrio_rast`: in memory, or opened lazily from `dst`.
#' @export
#' @examples
#' m <- outer(seq(-2, 2, length.out = 16), seq(-2, 2, length.out = 16),
#'            function(x, y) 500 * exp(-(x^2 + y^2)))
#' dem <- tr_raster(m, ext = c(xmin = 0, ymin = 0, xmax = 1600, ymax = 1600), crs = "EPSG:3857")
#' slp <- tr_dem(dem, "slope")
#' summary(tr_read(slp))
tr_dem <- function(
    x,
    processing,
    dst = NULL,
    color_file = NULL,
    band = 1L,
    z = 1,
    scale = NULL,
    xscale = NULL,
    yscale = NULL,
    azimuth = NULL,
    altitude = NULL,
    combined = FALSE,
    multidirectional = FALSE,
    igor = FALSE,
    alg = NULL,
    percent = FALSE,
    trigonometric = FALSE,
    zero_for_flat = FALSE,
    compute_edges = FALSE,
    alpha = FALSE,
    exact_color_entry = FALSE,
    nearest_color_entry = FALSE,
    format = NULL,
    compress = NULL,
    tile_size = NULL,
    bigtiff = FALSE,
    options = NULL,
    kernel_version = "3.12",
    max_memory_mib = NULL,
    overwrite = FALSE) {
  combined <- .scalar_lgl(combined, "combined")
  multidirectional <- .scalar_lgl(multidirectional, "multidirectional")
  igor <- .scalar_lgl(igor, "igor")
  percent <- .scalar_lgl(percent, "percent")
  trigonometric <- .scalar_lgl(trigonometric, "trigonometric")
  zero_for_flat <- .scalar_lgl(zero_for_flat, "zero_for_flat")
  compute_edges <- .scalar_lgl(compute_edges, "compute_edges")
  alpha <- .scalar_lgl(alpha, "alpha")
  exact_color_entry <- .scalar_lgl(exact_color_entry, "exact_color_entry")
  nearest_color_entry <- .scalar_lgl(nearest_color_entry, "nearest_color_entry")
  bigtiff <- .scalar_lgl(bigtiff, "bigtiff")
  overwrite <- .scalar_lgl(overwrite, "overwrite")
  if (!is.null(dst) && (!is.character(dst) || length(dst) != 1L || is.na(dst) || !nzchar(dst))) {
    stop("`dst` must be a single non-missing, non-empty file path; pass `band` and later options by name.", call. = FALSE)
  }
  .check_dst_overwrite(dst, overwrite)
  if (!is.null(color_file) && (!is.character(color_file) || length(color_file) != 1L || is.na(color_file) || !nzchar(color_file))) {
    stop("`color_file` must be a single non-missing, non-empty file path or `NULL`.", call. = FALSE)
  }
  if (missing(processing)) {
    stop("`processing` is required, e.g. \"slope\" or \"color-relief\".", call. = FALSE)
  }
  if (!is.character(processing) || length(processing) != 1L || is.na(processing)) {
    stop("`processing` must be a single non-missing character string.", call. = FALSE)
  }
  num <- function(v, name) {
    if (is.null(v) || (length(v) == 1L && is.na(v))) return(NaN)
    if (!is.numeric(v) || length(v) != 1L) stop(sprintf("`%s` must be a single numeric value or `NULL`.", name), call. = FALSE)
    as.double(v)
  }
  .check_tile_size(tile_size)
  opt_str <- function(v) if (is.null(v)) "" else as.character(v)[1L]
  co <- .pack_write_options(options, "options")
  keys <- co$keys
  vals <- co$vals
  proc_str <- as.character(processing)[1L]
  cf_str <- opt_str(color_file)
  band_i <- as.integer(band)[1L]
  z_d <- as.double(z)[1L]
  sc_d <- num(scale, "scale")
  xsc_d <- num(xscale, "xscale")
  ysc_d <- num(yscale, "yscale")
  az_d <- num(azimuth, "azimuth")
  alt_d <- num(altitude, "altitude")
  alg_str <- opt_str(alg)
  kv_str <- as.character(kernel_version)[1L]
  fmt_str <- opt_str(format)
  cmp_str <- opt_str(compress)
  ts_int <- if (is.null(tile_size)) 0L else as.integer(tile_size)[1L]
  mm_d <- num(max_memory_mib, "max_memory_mib")
  if (is.null(dst)) {
    if (!is.nan(mm_d)) {
      stop("`max_memory_mib` applies when `dst` is given", call. = FALSE)
    }
    if (nzchar(fmt_str) || nzchar(cmp_str) || ts_int > 0L || bigtiff || length(keys) > 0L) {
      stop("`format`, `compress`, `tile_size`, `bigtiff` and `options` apply when `dst` is given", call. = FALSE)
    }
    est_bytes <- .with_rast_io(x, function(rh) {
      tr_dem_planned_bytes_impl(
        rh,
        proc_str,
        cf_str,
        band_i,
        z_d,
        sc_d,
        xsc_d,
        ysc_d,
        az_d,
        alt_d,
        combined,
        multidirectional,
        igor,
        alg_str,
        percent,
        trigonometric,
        zero_for_flat,
        compute_edges,
        alpha,
        exact_color_entry,
        nearest_color_entry,
        kv_str
      )
    })
    .warn_large_in_memory(est_bytes, "tr_dem()")
  }
  h <- .with_rast_io(x, function(rh) {
    tr_dem_impl(
      rh,
      proc_str,
      opt_str(dst),
      cf_str,
      band_i,
      z_d,
      sc_d,
      xsc_d,
      ysc_d,
      az_d,
      alt_d,
      combined,
      multidirectional,
      igor,
      alg_str,
      percent,
      trigonometric,
      zero_for_flat,
      compute_edges,
      alpha,
      exact_color_entry,
      nearest_color_entry,
      fmt_str,
      cmp_str,
      ts_int,
      bigtiff,
      keys,
      vals,
      kv_str,
      mm_d
    )
  })
  .wrap_dst_rast(h, dst)
}

#' Fill Raster Nodata Holes
#'
#' Fills holes in one band of a `terrio_rast` using GDAL's four-quadrant
#' search and optional 3x3 smoothing (`terrio::ops::fill_nodata`, matching
#' `gdal raster fill-nodata` / `GDALFillNodata` and Python's
#' `terrio.fill_nodata()`).
#'
#' @details
#' From a lazy `x` (or lazy `mask`), only the band being filled (and band 1
#' of `mask`, or `x`'s own validity mask) is read, but the whole band being
#' filled is held in memory (including when writing to `dst`). Pixels without
#' valid donors within `max_distance` are left unchanged (except under
#' `"nearest"`, where GDAL writes `0` at fringe pixels just beyond the search
#' distance). Complex bands are not supported.
#'
#' @param x A `terrio_rast` or raster file path / URL.
#' @param dst Optional output path. The result is written there and
#'   `tr_fill_nodata()` returns it opened lazily.
#' @param band 1-based index of the band to fill (default `1L`).
#' @param mask Optional `terrio_rast` of the size of `x`, or a path, matrix, or
#'   other input of [tr_raster()], whose band 1 is zero (`FALSE` in a matrix)
#'   at holes and nonzero at valid donor pixels. Its values are rounded and
#'   clamped to `0..255`, as GDAL reads a mask, so `-1`, `0.1`, and `NA` are
#'   zero. Replaces `x`'s own validity mask and nodata value.
#' @param max_distance Maximum search distance in pixels (default `100`); `0`
#'   searches the whole raster.
#' @param interpolation Method used to combine donors from the four quadrants:
#'   `"inv_dist"` (default, inverse-distance weighting) or `"nearest"` (nearest
#'   quadrant donor with GDAL's tie-breaking order).
#' @param smoothing_iterations Non-negative integer number of 3x3 mean-filter
#'   smoothing passes applied to filled pixels in `Float32` (default `0L`).
#'   Original valid pixels and first/last rows are never smoothed.
#' @param format Output format name for `dst` (e.g. `"GTiff"`, `"COG"`);
#'   default from the file extension. VRT output is not supported.
#' @param compress Output compression for `dst` (e.g. `"DEFLATE"`).
#' @param tile_size Output tile size in pixels for `dst`.
#' @param bigtiff Logical; write a BigTIFF to `dst`.
#' @param options Named list, named vector, or `"KEY=VALUE"` character strings
#'   of creation options for `dst`; names are case-insensitive and must be
#'   unique.
#' @param overwrite Logical; when `FALSE` (default), refuse to replace an
#'   existing file at `dst`.
#' @return A single-band `terrio_rast` keeping the source's data type,
#'   georeferencing, nodata value, band name, unit, scale, offset, and color
#'   table (without stale statistics): in memory when `dst` is `NULL` (save
#'   with [tr_write()] or pass `dst` before calling `saveRDS()`), or opened
#'   lazily from `dst`.
#' @export
#' @examples
#' m <- matrix(c(0, 1, 2, 3, NA, 5, 6, 7, 8), 3, 3, byrow = TRUE)
#' r <- tr_raster(m, ext = c(xmin = 0, ymin = 0, xmax = 3, ymax = 3), crs = "EPSG:32610")
#' as.matrix(tr_fill_nodata(r, max_distance = 1))
tr_fill_nodata <- function(
    x,
    dst = NULL,
    band = 1L,
    mask = NULL,
    max_distance = 100,
    interpolation = c("inv_dist", "nearest"),
    smoothing_iterations = 0L,
    format = NULL,
    compress = NULL,
    tile_size = NULL,
    bigtiff = FALSE,
    options = NULL,
    overwrite = FALSE) {
  bigtiff <- .scalar_lgl(bigtiff, "bigtiff")
  overwrite <- .scalar_lgl(overwrite, "overwrite")
  if (!is.null(dst) && (!is.character(dst) || length(dst) != 1L || is.na(dst) || !nzchar(dst))) {
    stop("`dst` must be a single non-missing, non-empty file path; pass `band` and later options by name.", call. = FALSE)
  }
  .check_dst_overwrite(dst, overwrite)
  if (!is.numeric(band) || length(band) != 1L || !is.finite(band) || band < 1 ||
      band != floor(band) || band > .Machine$integer.max) {
    stop("`band` must be a 1-based integer.", call. = FALSE)
  }
  if (!is.numeric(max_distance) || length(max_distance) != 1L || !is.finite(max_distance) || max_distance < 0) {
    stop("`max_distance` must be a single non-negative finite number.", call. = FALSE)
  }
  interpolation <- if (missing(interpolation) || identical(interpolation, c("inv_dist", "nearest"))) {
    "inv_dist"
  } else {
    tolower(trimws(.scalar_str(interpolation, "interpolation")))
  }
  if (!interpolation %in% c("inv_dist", "nearest")) {
    stop("`interpolation` must be `\"inv_dist\"` or `\"nearest\"`.", call. = FALSE)
  }
  if (!is.numeric(smoothing_iterations) || length(smoothing_iterations) != 1L || !is.finite(smoothing_iterations) ||
      smoothing_iterations < 0 || smoothing_iterations != floor(smoothing_iterations) ||
      smoothing_iterations > .Machine$integer.max) {
    stop("`smoothing_iterations` must be a non-negative integer.", call. = FALSE)
  }
  fmt_str <- .scalar_str(format, "format", allow_null = TRUE)
  cmp_str <- .scalar_str(compress, "compress", allow_null = TRUE)
  .check_tile_size(tile_size)
  ts_int <- if (is.null(tile_size)) 0L else as.integer(tile_size)
  co <- .pack_write_options(options, "options")
  if (is.null(dst) && (nzchar(fmt_str) || nzchar(cmp_str) || ts_int > 0L || bigtiff || length(co$keys) > 0L)) {
    stop("`format`, `compress`, `tile_size`, `bigtiff` and `options` apply when `dst` is given", call. = FALSE)
  }
  if (!inherits(x, "terrio_rast")) {
    x <- tr_raster(x)
  }
  if (!is.null(mask) && !inherits(mask, "terrio_rast")) {
    mask <- tr_raster(mask)
  }
  dst_str <- if (is.null(dst)) "" else as.character(dst)[1L]
  fill <- function(mask_h) {
    .with_rast_io(x, function(rh) {
      tr_fill_nodata_impl(
        rh,
        dst_str,
        as.integer(band),
        as.double(max_distance),
        interpolation,
        as.integer(smoothing_iterations),
        fmt_str,
        cmp_str,
        ts_int,
        bigtiff,
        co$keys,
        co$vals,
        mask_h
      )
    })
  }
  h <- if (is.null(mask)) fill(NULL) else .with_rast_io(mask, fill)
  .wrap_dst_rast(h, dst)
}

#' Fill Missing Pixels by Interpolation
#'
#' Fills the missing pixels of one band from all its valid ones, without a search
#' distance (`terrio::ops::interpolate_na`), as `terrio interpolate-na` and
#' Python's `terrio.interpolate_na()` do.
#'
#' Distances are in the raster's coordinates, so pixels that are not square are
#' taken into account. Rotated rasters are supported; sheared ones and complex
#' bands are not. From a lazy `x`, only the band to fill and, without `mask`, the
#' file's mask are read.
#'
#' @param x A `terrio_rast` or raster file path / URL.
#' @param method Interpolation method: `"nearest"` (default), which keeps the
#'   band's type; `"linear"` over the Delaunay triangulation of the valid pixels;
#'   or `"cubic"` (Clough-Tocher). `"linear"` and `"cubic"` give `"float64"` and
#'   give nodata outside the convex hull of the valid pixels, or leave these pixels
#'   unchanged if the band has no nodata value.
#' @param band 1-based index of the band to fill (default `1L`).
#' @param mask Optional `terrio_rast` of the size of `x`, or a path, matrix or
#'   other input of [tr_raster()], whose first band is zero (`FALSE` in a matrix)
#'   at the pixels to fill and nonzero at the valid ones. Its values are rounded and
#'   clamped to 0-255, as GDAL reads a mask, so -1, 0.1 and `NA` are zero. It replaces the nodata
#'   value and the mask of `x`, which are used by default.
#' @param nan_missing Logical; also fill `NaN` pixels, whatever `mask` and the
#'   nodata value say. Otherwise a `NaN` that is not the nodata value counts as
#'   valid, and spreads to the pixels filled from it. The `NA` and `NaN` of a
#'   matrix given to [tr_raster()] are nodata, so they need no `nan_missing`.
#' @return A single-band `terrio_rast`, with the band's nodata value, name, unit,
#'   scale and offset, and its color table with `"nearest"`.
#' @export
#' @examples
#' m <- outer(1:5, 1:5, function(i, j) 10 * i + j)
#' m[3, 2:4] <- NA
#' r <- tr_raster(m, ext = c(xmin = 0, ymin = 0, xmax = 5, ymax = 5), crs = "EPSG:3857")
#' as.matrix(tr_interpolate_na(r, "linear"))
tr_interpolate_na <- function(
    x,
    method = c("nearest", "linear", "cubic"),
    band = 1L,
    mask = NULL,
    nan_missing = FALSE) {
  method <- match.arg(method)
  if (!is.numeric(band) || length(band) != 1L || !is.finite(band) || band < 1 ||
      band != floor(band) || band > .Machine$integer.max) {
    stop("`band` must be a 1-based integer.", call. = FALSE)
  }
  nan_missing <- .scalar_lgl(nan_missing, "nan_missing")
  if (!inherits(x, "terrio_rast")) {
    x <- tr_raster(x)
  }
  if (!is.null(mask) && !inherits(mask, "terrio_rast")) {
    mask <- tr_raster(mask)
  }
  fill <- function(mask_h) {
    .with_rast_io(x, function(rh) {
      tr_interpolate_na_impl(rh, method, as.integer(band), nan_missing, mask_h)
    })
  }
  h <- if (is.null(mask)) fill(NULL) else .with_rast_io(mask, fill)
  .new_terrio_rast(h)
}

# A length-2 input whose order is ambiguous, read only by name.
.named_pair <- function(v, nms, arg) {
  if (length(v) != 2L || !all(nms %in% names(v))) {
    stop(sprintf("`%s` must be named, e.g. `c(%s = , %s = )`.", arg, nms[1L], nms[2L]), call. = FALSE)
  }
  as.double(v[nms])
}

#' Generate Contour Lines or Polygons from a Raster
#'
#' Extracts contour lines, or with `polygons = TRUE` filled contour polygons
#' between consecutive levels, from a `terrio_rast` band using marching squares
#' (`terrio::ops::contour`, matching `gdal_contour` in GDAL 3.13.3).
#'
#' @param x A `terrio_rast` or raster file path.
#' @param band 1-based band index (default `1L`).
#' @param interval Positive elevation interval between contour levels.
#' @param offset Offset applied to interval levels (default `0`).
#' @param exp_base Exponential base `exp_base^k` for levels (cannot be combined
#'   with `interval`).
#' @param levels Fixed numeric contour levels, or character vector including
#'   `"min"` / `"max"` for the raster's range.
#' @param nodata Override the dataset's nodata value.
#' @param ignore_nodata Logical; treat declared nodata values as valid data.
#' @param with_z Logical; store the contour elevation as vertex Z coordinates.
#' @param field_name Name of the elevation field for line contours (default `"ELEV"`).
#' @param polygons Logical; emit polygons between consecutive levels instead of lines.
#' @param min_field_name,max_field_name Field names for lower/upper bounds when
#'   `polygons = TRUE` (defaults `"ELEV_MIN"` and `"ELEV_MAX"`).
#' @param layer_name Output layer name (default `"contour"`).
#' @return An in-memory `terrio_vect` (save the path returned by [tr_write()]
#'   or reopen it with [tr_vector()] before calling `saveRDS()`).
#' @export
#' @examples
#' m <- outer(seq(-2, 2, length.out = 16), seq(-2, 2, length.out = 16),
#'            function(x, y) 100 * exp(-(x^2 + y^2)))
#' dem <- tr_raster(m, ext = c(xmin = 0, ymin = 0, xmax = 160, ymax = 160), crs = "EPSG:3857")
#' contours <- tr_contour(dem, interval = 25)
#' dim(contours)
tr_contour <- function(
    x,
    band = 1L,
    interval = NULL,
    offset = 0,
    exp_base = NULL,
    levels = NULL,
    nodata = NULL,
    ignore_nodata = FALSE,
    with_z = FALSE,
    field_name = "ELEV",
    polygons = FALSE,
    min_field_name = "ELEV_MIN",
    max_field_name = "ELEV_MAX",
    layer_name = "contour") {
  ignore_nodata <- .scalar_lgl(ignore_nodata, "ignore_nodata")
  with_z <- .scalar_lgl(with_z, "with_z")
  polygons <- .scalar_lgl(polygons, "polygons")
  if (!inherits(x, "terrio_rast")) {
    x <- tr_raster(x)
  }
  if (!is.numeric(band) || length(band) != 1L || !is.finite(band) || band < 1 ||
      band != floor(band) || band > .Machine$integer.max) {
    stop("`band` must be a 1-based integer >= 1.", call. = FALSE)
  }
  if (!is.numeric(offset) || length(offset) != 1L || !is.finite(offset)) {
    stop("`offset` must be a single finite number.", call. = FALSE)
  }
  if (!is.null(interval) && (!is.numeric(interval) || length(interval) != 1L || !is.finite(interval))) {
    stop("`interval` must be a single finite number.", call. = FALSE)
  }
  if (!is.null(exp_base) && (!is.numeric(exp_base) || length(exp_base) != 1L || !is.finite(exp_base))) {
    stop("`exp_base` must be a single finite number.", call. = FALSE)
  }
  if (!is.null(nodata) && (!is.numeric(nodata) || length(nodata) != 1L || .is_na_only(nodata))) {
    stop("`nodata` must be a single number (not `NA`).", call. = FALSE)
  }
  if (!is.null(levels) && anyNA(levels)) {
    stop("`levels` cannot contain `NA`.", call. = FALSE)
  }
  field_name <- .scalar_str(field_name, "field_name")
  min_field_name <- .scalar_str(min_field_name, "min_field_name")
  max_field_name <- .scalar_str(max_field_name, "max_field_name")
  layer_name <- .scalar_str(layer_name, "layer_name")
  lv_vec <- if (is.null(levels)) {
    character()
  } else if (is.numeric(levels)) {
    sprintf("%.17g", as.double(levels))
  } else {
    as.character(levels)
  }
  h <- .with_rast_io(x, function(rh) {
    tr_contour_impl(
      rh,
      as.integer(band)[1L],
      if (is.null(interval)) numeric() else as.double(interval),
      as.double(offset)[1L],
      if (is.null(exp_base)) numeric() else as.double(exp_base),
      lv_vec,
      if (is.null(nodata)) numeric() else as.double(nodata),
      ignore_nodata,
      with_z,
      field_name,
      polygons,
      min_field_name,
      max_field_name,
      layer_name
    )
  })
  .new_terrio_vect(h)
}

#' Polygonize Connected Raster Regions
#'
#' Converts connected regions of equal-valued pixels in one raster band into a
#' `terrio_vect` layer of polygons (`terrio::ops::polygonize`, matching
#' `gdal_polygonize` and Python's `terrio.polygonize()`).
#'
#' @details
#' `tr_polygonize()` reads the entire input raster (and any `mask` raster) into
#' memory today (including when `dst` is given). Polygon vertices lie on pixel
#' corners, exterior rings run counter-clockwise, and interior holes run
#' clockwise. Pixels that are `NaN`, nodata (unless `ignore_nodata = TRUE`), or
#' `0` or `NA`/`NaN` in `mask` are omitted. Complex bands are not supported.
#'
#' @param x A `terrio_rast` or raster file path / URL.
#' @param dst Optional output vector path. When given, the polygon layer is
#'   written there and `tr_polygonize()` returns the resulting `terrio_vect`.
#' @param band 1-based index of the band to polygonize (default `1L`).
#' @param field_name Name of the attribute field receiving the pixel values
#'   (default `"DN"`).
#' @param layer_name Output layer name. Defaults to the stem of `dst` when
#'   `dst` is given, or `"polygonized"` otherwise.
#' @param connectedness Pixel connectivity: `4L` (default, edge-adjacent
#'   pixels) or `8L` (also connect diagonally across corners).
#' @param ignore_nodata Logical; when `TRUE`, polygonize declared nodata pixels
#'   as data (`NaN` is still omitted).
#' @param mask Optional `terrio_rast` of the size of `x`, or a path, matrix, or
#'   other input of [tr_raster()], whose band 1 is zero (`FALSE` in a matrix) or
#'   `NA`/`NaN` at pixels to omit and nonzero at pixels to include.
#' @param format Output vector format short name for `dst` (e.g. `"GPKG"`,
#'   `"FlatGeobuf"`, `"GeoJSON"`); default from the file extension.
#' @param options Named list, named vector, or `"KEY=VALUE"` character strings
#'   of vector creation options for `dst`; names are case-insensitive and must
#'   be unique.
#' @param append Logical; append features to an existing layer of the same name
#'   in `dst`. Cannot be combined with `overwrite = TRUE`.
#' @param overwrite Logical; replace an existing file or GeoPackage layer of
#'   the same name at `dst`. Cannot be combined with `append = TRUE`.
#' @return An in-memory `terrio_vect` with one polygon feature per connected
#'   region and pixel values in `field_name` (save `dst` or the path returned
#'   by [tr_write()], or reopen it with [tr_vector()], before calling
#'   `saveRDS()`).
#' @export
#' @examples
#' m <- matrix(c(1, 1, 2, 1, 1, 2, 3, 3, 3), 3, 3, byrow = TRUE)
#' r <- tr_raster(m, ext = c(xmin = 0, ymin = 0, xmax = 3, ymax = 3), crs = "EPSG:32610")
#' polys <- tr_polygonize(r, field_name = "val")
#' dim(polys)
tr_polygonize <- function(
    x,
    dst = NULL,
    band = 1L,
    field_name = "DN",
    layer_name = NULL,
    connectedness = 4L,
    ignore_nodata = FALSE,
    mask = NULL,
    format = NULL,
    options = NULL,
    append = FALSE,
    overwrite = FALSE) {
  ignore_nodata <- .scalar_lgl(ignore_nodata, "ignore_nodata")
  append <- .scalar_lgl(append, "append")
  overwrite <- .scalar_lgl(overwrite, "overwrite")
  if (append && overwrite) {
    stop("`append` and `overwrite` cannot both be `TRUE`.", call. = FALSE)
  }
  if (!is.null(dst) && (!is.character(dst) || length(dst) != 1L || is.na(dst) || !nzchar(dst))) {
    stop("`dst` must be a single non-missing, non-empty file path; pass `band` and later options by name.", call. = FALSE)
  }
  dst_str <- if (is.null(dst)) "" else path.expand(as.character(dst)[1L])
  if (!is.null(dst) && (file.exists(dst_str) || dir.exists(dst_str)) && !append && !overwrite) {
    stop(sprintf("File already exists: %s (set `overwrite = TRUE` or `append = TRUE` to update it).", dst_str), call. = FALSE)
  }
  if (!is.numeric(band) || length(band) != 1L || !is.finite(band) || band < 1 ||
      band != floor(band) || band > .Machine$integer.max) {
    stop("`band` must be a 1-based integer.", call. = FALSE)
  }
  field_name <- .scalar_str(field_name, "field_name")
  if (!nzchar(trimws(field_name))) {
    stop("`field_name` must be a non-empty character string.", call. = FALSE)
  }
  layer_str <- .scalar_str(layer_name, "layer_name", allow_null = TRUE)
  if (!is.null(layer_name) && !nzchar(trimws(layer_str))) {
    stop("`layer_name` must be `NULL` or a non-empty character string.", call. = FALSE)
  }
  if (!is.numeric(connectedness) || length(connectedness) != 1L || !is.finite(connectedness) ||
      connectedness != floor(connectedness) || !connectedness %in% c(4, 8)) {
    stop("`connectedness` must be `4` or `8`.", call. = FALSE)
  }
  fmt_str <- .scalar_str(format, "format", allow_null = TRUE)
  co <- .pack_write_options(options, "options")
  if (is.null(dst) && (nzchar(fmt_str) || length(co$keys) > 0L || append || overwrite)) {
    stop("`format`, `options`, `append` and `overwrite` apply when `dst` is given", call. = FALSE)
  }
  if (!inherits(x, "terrio_rast")) {
    x <- tr_raster(x)
  }
  if (!is.null(mask) && !inherits(mask, "terrio_rast")) {
    mask <- tr_raster(mask)
  }
  run_poly <- function(mask_h) {
    .with_rast_io(x, function(rh) {
      tr_polygonize_impl(
        rh,
        dst_str,
        as.integer(band),
        field_name,
        layer_str,
        as.integer(connectedness),
        ignore_nodata,
        fmt_str,
        co$keys,
        co$vals,
        append,
        overwrite,
        mask_h
      )
    })
  }
  h <- if (is.null(mask)) run_poly(NULL) else .with_rast_io(mask, run_poly)
  .new_terrio_vect(h)
}

#' Burn Vector Geometries into a Raster
#'
#' Rasterizes the active layer of `x` into a `terrio_rast` (`terrio::ops::rasterize`,
#' matching `gdal_rasterize` in GDAL 3.13.3).
#'
#' @param x A `terrio_vect`, or an object accepted by [tr_vector()].
#' @param burn Numeric value(s) to burn (a single number or one per output band).
#' @param attribute Name of a numeric attribute field whose values are burned.
#' @param where Optional OGR SQL `WHERE` filter selecting features to burn.
#' @param res Output pixel size: one positive number or named `c(x = , y = )`.
#' @param size Output grid size in pixels, named `c(width = , height = )` (one
#'   entry may be `0L` to derive it from the input layer's aspect ratio, as
#'   `gdal_rasterize -ts` does in GDAL 3.13.3, even when `ext` is supplied).
#' @param ext Output extent: named `c(xmin = , ymin = , xmax = , ymax = )`,
#'   `terra::ext()`, `sf::st_bbox()`, `terrio_bounds`, `terrio_rast`, or
#'   `terrio_vect`. An `sf::st_bbox()` in another CRS than the output grid is
#'   an error.
#' @param target_aligned_pixels Logical; align `ext` to multiples of `res`.
#' @param like Optional template `terrio_rast` or path supplying grid and CRS.
#'   Cannot be combined with `res`, `size`, `ext`, `target_aligned_pixels`, or
#'   `background`.
#' @param background Optional `terrio_rast` or path copied into memory as the
#'   base raster before burning. Cannot be combined with `like`, `res`, `size`,
#'   `ext`, `target_aligned_pixels`, `datatype`, `init`, `nodata`, or `crs`.
#' @param datatype Optional output pixel type (e.g. `"Byte"`, `"Int32"`,
#'   `"Float32"`, `"Float64"`).
#' @param init Optional initial pixel value(s) before burning.
#' @param nodata Optional output nodata value.
#' @param all_touched Logical; burn every pixel touched by lines or polygons.
#' @param add Logical; add burned values to existing pixels instead of replacing.
#' @param crs Optional CRS string assigned to the output raster without
#'   reprojecting geometries (as `gdal_rasterize -a_srs` does); when omitted,
#'   geometries in another CRS than the target grid's are reprojected.
#' @param layer Optional character vector of layer names to burn when `x` is a
#'   multi-layer container. Multi-layer inputs error unless `layer` is given or a
#'   layer was already selected with `tr_vector(x, layer = ...)`.
#' @return An in-memory `terrio_rast` (save the path returned by [tr_write()]
#'   or reopen it with [tr_raster()] before calling `saveRDS()`).
#' @export
#' @examples
#' poly <- tr_vector("POLYGON ((2 2, 8 2, 8 8, 2 8, 2 2))", crs = "EPSG:4326")
#' r <- tr_rasterize(poly, burn = 1, res = 1, ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10))
#' dim(r)
tr_rasterize <- function(
    x,
    burn = NULL,
    attribute = NULL,
    where = NULL,
    res = NULL,
    size = NULL,
    ext = NULL,
    target_aligned_pixels = FALSE,
    like = NULL,
    background = NULL,
    datatype = NULL,
    init = NULL,
    nodata = NULL,
    all_touched = FALSE,
    add = FALSE,
    crs = NULL,
    layer = NULL) {
  target_aligned_pixels <- .scalar_lgl(target_aligned_pixels, "target_aligned_pixels")
  all_touched <- .scalar_lgl(all_touched, "all_touched")
  add <- .scalar_lgl(add, "add")
  if (!is.null(layer)) {
    if (!is.character(layer) || !length(layer) || anyNA(layer) || any(!nzchar(trimws(layer)))) {
      stop("`layer` must be `NULL` or non-empty character layer name(s).", call. = FALSE)
    }
  }
  if (!inherits(x, "terrio_vect")) {
    x <- if (length(layer) == 1L && is.character(x) && length(x) == 1L && !is.na(x) &&
        (file.exists(x) || !isTRUE(tr_is_geometry_text_impl(x)))) {
      tr_vector(x, layer = layer)
    } else {
      tr_vector(x)
    }
  }
  explicit_layer <- .vect_layer_selected(x)
  all_layers <- .vect_handle(x)$layer_names()
  if (is.null(layer) && !explicit_layer && length(all_layers) > 1L) {
    stop(
      sprintf(
        "The dataset has %d layers (%s); choose with `layer` (or `tr_vector(x, layer = ...)`).",
        length(all_layers),
        paste(all_layers, collapse = ", ")
      ),
      call. = FALSE
    )
  }
  if (!is.null(like) && !is.null(background)) {
    stop("Specify either `like` or `background`, not both.", call. = FALSE)
  }
  if (!is.null(like) && (!is.null(res) || !is.null(size) || !is.null(ext) || target_aligned_pixels)) {
    stop(
      "`like` already sets the output grid; do not combine it with `res`, `size`, `ext`, or `target_aligned_pixels`.",
      call. = FALSE
    )
  }
  if (!is.null(res) && !is.null(size)) {
    stop("Specify either `res` or `size`, not both.", call. = FALSE)
  }
  if (target_aligned_pixels && is.null(res)) {
    stop("`target_aligned_pixels = TRUE` requires `res`.", call. = FALSE)
  }
  if (!is.null(burn) && (!is.numeric(burn) || length(burn) < 1L || any(.is_na_only(burn)))) {
    stop("`burn` must be numeric without `NA`.", call. = FALSE)
  }
  if (!is.null(init) && (!is.numeric(init) || length(init) < 1L || any(.is_na_only(init)))) {
    stop("`init` must be numeric without `NA`.", call. = FALSE)
  }
  if (!is.null(nodata) && (!is.numeric(nodata) || length(nodata) != 1L || .is_na_only(nodata))) {
    stop("`nodata` must be a single number (not `NA`).", call. = FALSE)
  }
  attribute_str <- .scalar_str(attribute, "attribute", allow_null = TRUE)
  where_str <- .scalar_str(where, "where", allow_null = TRUE)
  datatype_str <- .scalar_str(datatype, "datatype", allow_null = TRUE)
  crs_str <- .scalar_str(crs, "crs", allow_null = TRUE)
  res_vec <- if (is.null(res) || length(res) == 1L) as.double(res) else .named_pair(res, c("x", "y"), "res")
  if (length(res_vec) && (!all(is.finite(res_vec)) || any(res_vec <= 0))) {
    stop("`res` must be finite and strictly positive.", call. = FALSE)
  }
  ext_vec <- if (is.null(ext)) numeric() else .ext_internal(ext, "ext")
  if (length(ext_vec) == 4L && (ext_vec[2L] <= ext_vec[1L] || ext_vec[4L] <= ext_vec[3L])) {
    stop("`ext` must have positive width (`xmax > xmin`) and height (`ymax > ymin`).", call. = FALSE)
  }
  sz_vec <- if (is.null(size)) {
    integer()
  } else {
    sz_pair <- .named_pair(size, c("width", "height"), "size")
    if (!is.numeric(sz_pair) || !all(is.finite(sz_pair)) || any(sz_pair < 0) ||
        any(sz_pair != floor(sz_pair)) || any(sz_pair > .Machine$integer.max)) {
      stop("`size` must contain finite non-negative integers.", call. = FALSE)
    }
    as.integer(sz_pair)
  }

  if (!is.null(like) && !inherits(like, "terrio_rast")) {
    like <- tr_raster(like)
  }
  if (!is.null(background) && !inherits(background, "terrio_rast")) {
    background <- tr_raster(background)
  }
  if (!is.null(ext) && is.null(background) && inherits(ext, "bbox")) {
    out_crs <- if (nzchar(crs_str)) {
      crs_str
    } else {
      ref_x <- if (!is.null(layer)) tr_vector(x, layer = layer[1L]) else x
      tr_crs(ref_x)$wkt
    }
    .check_bbox_crs_str(ext, out_crs)
  }

  layer_vec <- if (is.null(layer)) character() else as.character(layer)
  run_with_bg <- function(like_h) {
    call_impl <- function(bg_h) {
      tr_rasterize_impl(
        .vect_handle(x),
        if (is.null(burn)) numeric() else as.double(burn),
        attribute_str,
        where_str,
        res_vec,
        ext_vec,
        sz_vec,
        target_aligned_pixels,
        datatype_str,
        if (is.null(init)) numeric() else as.double(init),
        if (is.null(nodata)) numeric() else as.double(nodata),
        all_touched,
        add,
        crs_str,
        layer_vec,
        like_h,
        bg_h
      )
    }
    if (is.null(background)) call_impl(NULL) else .with_rast_io(background, call_impl)
  }

  h <- if (is.null(like)) run_with_bg(NULL) else .with_rast_io(like, run_with_bg)
  .new_terrio_rast(h)
}

#' Sample Raster Pixel Values at Positions
#'
#' Queries pixel values of a `terrio_rast` at coordinate positions or vector
#' geometries (`terrio::ops::pixel_info`, matching `gdal raster pixel-info` and
#' `GDALRasterInterpolateAtPoint` in GDAL 3.13.3). For window-capable raster
#' formats, only the 64 x 64 pixel blocks around the queried positions are
#' read (formats without a windowed reader are read whole when opened).
#'
#' @param x A `terrio_rast` or raster file path / URL.
#' @param y Positions to query: a `terrio_vect` (or `sf`, `sfc`, `SpatVector`,
#'   `'wk'` vector, `nanoarrow_array_stream`, raw bytes, WKT/GeoJSON string, or
#'   vector file path / URL — queried at point coordinates, or at centroids of
#'   non-point geometries, omitting features with missing or empty geometries as
#'   `gdal raster pixel-info` in GDAL 3.13.3 does); or a `data.frame` or matrix
#'   with columns named `"x"` and `"y"`, an unnamed 2-column numeric matrix, or
#'   a length-2 numeric vector `c(x, y)`.
#' @param position_crs Coordinate system of `y`: `"pixel"` (0-based fractional
#'   column and line from the raster's top-left corner, with pixel centers at
#'   `(0.5, 0.5)`, `(1.5, 0.5)`, ...), `"dataset"` (coordinates in `x`'s CRS),
#'   or a CRS string (`"EPSG:4326"`, WKT, PROJ, PROJJSON) with longitude/easting
#'   first. When `NULL` (default), vector inputs use `y`'s CRS when it has one
#'   (otherwise `"pixel"`), and coordinate inputs use `"pixel"`, matching
#'   `gdal raster pixel-info` and Python's `terrio.pixel_info()`.
#' @param bands Optional 1-based integer band indices, logical vector, or band
#'   names (all bands by default).
#' @param overview Optional 0-based overview level, as in [tr_overviews()]
#'   (`NULL` for full resolution; positions remain full-resolution coordinates).
#' @param resampling Interpolation method: `"nearest"` (default), `"bilinear"`,
#'   `"cubic"`, or `"cubicspline"`.
#' @param unscale Logical; apply band scale/offset metadata when `TRUE`
#'   (default).
#' @param bind Logical; when `TRUE`, prepend the input columns of `y`
#'   (attributes of sampled vector features — with 64-bit integers outside
#'   `[-2^53, 2^53]` returned as `bit64::integer64` when optional `'bit64'` is
#'   installed, or lossless `character` when `'bit64'` is absent,
#'   `options(terrio.use_bit64 = FALSE)` is set, or a column contains `-2^63` —
#'   or columns of a coordinate `data.frame` / matrix / `c(x, y)`). Errors if a
#'   band column name collides with a bound column name.
#' @param layer Optional name of the layer of `y` to use when `y` is a vector
#'   dataset. Multi-layer inputs error unless `layer` is given or a layer was
#'   already selected with `tr_vector(y, layer = ...)`.
#' @return A `data.frame` with one numeric (`double`) column per queried band
#'   (named by `names(x)`), with off-raster positions, nodata pixels, and
#'   missing (`NA`/`NaN`) coordinates mapped to `NA` (preceded by bound input
#'   columns when `bind = TRUE`). As in [tr_read()], band values are converted
#'   to IEEE 754 `double`, so 64-bit integer rasters outside `[-2^53, 2^53]`
#'   cannot be represented losslessly.
#' @export
#' @examples
#' r <- tr_raster(matrix(seq_len(12), 3, 4, byrow = TRUE),
#'                ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 3), crs = "EPSG:4326")
#' tr_sample(r, cbind(c(0.5, 2.5), c(0.5, 1.5)))
#' tr_sample(r, tr_vector(data.frame(x = 1.5, y = 1.5, id = "site_a"), crs = "EPSG:4326"), bind = TRUE)
tr_sample <- function(
    x,
    y,
    position_crs = NULL,
    bands = NULL,
    overview = NULL,
    resampling = "nearest",
    unscale = TRUE,
    bind = FALSE,
    layer = NULL) {
  if (!inherits(x, "terrio_rast")) {
    x <- tr_raster(x)
  }
  pos_crs_str <- .scalar_str(position_crs, "position_crs", allow_null = TRUE)
  if (!is.null(position_crs) && !nzchar(trimws(pos_crs_str))) {
    stop("`position_crs` must be `\"pixel\"`, `\"dataset\"`, a CRS string, or `NULL`.", call. = FALSE)
  }
  resampling <- .scalar_str(resampling, "resampling")
  unscale <- .scalar_lgl(unscale, "unscale")
  bind <- .scalar_lgl(bind, "bind")
  if (is.null(overview)) {
    ov_int <- -1L
  } else {
    if (!is.numeric(overview) || length(overview) != 1L || !is.finite(overview) ||
        overview < 0 || overview != floor(overview) || overview > .Machine$integer.max) {
      stop("`overview` must be a 0-based integer >= 0.", call. = FALSE)
    }
    ov_int <- as.integer(overview)[1L]
  }
  if (!is.null(bands)) {
    if (is.numeric(bands) && (anyNA(bands) || any(!is.finite(bands)) ||
        any(bands != floor(bands)) || any(bands > .Machine$integer.max) ||
        any(bands < -.Machine$integer.max))) {
      stop("`bands` must contain 1-based integers.", call. = FALSE)
    }
    band_idx <- .resolve_band_indices(x, bands)
  } else {
    band_idx <- integer()
  }

  assemble_df <- function(band_cols, extra_cols, n_rows, extra_noun) {
    if (bind && length(extra_cols) > 0L) {
      clash <- intersect(names(band_cols), names(extra_cols))
      if (length(clash) > 0L) {
        stop(
          sprintf(
            "`bind = TRUE` would give band column(s) %s the name of an %s; rename the %s or use `bind = FALSE`.",
            paste0("'", clash, "'", collapse = ", "),
            extra_noun,
            sub("^input ", "", extra_noun)
          ),
          call. = FALSE
        )
      }
      cols <- c(extra_cols, band_cols)
    } else {
      cols <- band_cols
    }
    class(cols) <- "data.frame"
    attr(cols, "row.names") <- seq_len(n_rows)
    cols
  }

  is_vect_input <- inherits(y, c("terrio_vect", "sf", "sfc", "SpatVector", "wk_vctr", "wk_rcrd", "nanoarrow_array_stream")) ||
    is.raw(y) || is.character(y)

  if (is_vect_input) {
    v <- .resolve_single_vect_layer(y, layer, "y")
    use_b64 <- if (bind) .use_bit64() else FALSE
    out <- .with_rast_io(x, function(rh) {
      tr_sample_impl(
        rh,
        numeric(),
        numeric(),
        pos_crs_str,
        resampling,
        band_idx,
        ov_int,
        unscale,
        bind,
        use_b64,
        .vect_handle(v)
      )
    })
    attrs <- if (bind && length(out$attrs) > 0L) {
      lapply(out$attrs, function(col) if (is.list(col)) I(col) else col)
    } else {
      NULL
    }
    n_rows <- if (length(out$bands) > 0L) length(out$bands[[1L]]) else 0L
    return(assemble_df(out$bands, attrs, n_rows, "attribute"))
  }
  if (!is.null(layer)) {
    stop("`layer` applies only when `y` is a vector dataset.", call. = FALSE)
  }

  xy <- y
  from_vector <- (is.numeric(xy) || inherits(xy, "integer64")) && is.null(dim(xy))
  orig_cols <- NULL
  if (from_vector && length(xy) == 2L) {
    nv <- names(xy)
    if (inherits(xy, "integer64")) {
      xy_vals <- .coord_double(xy)
      xy <- matrix(xy_vals, nrow = 1L, ncol = 2L, dimnames = if (!is.null(nv)) list(NULL, nv) else NULL)
    } else {
      xy <- matrix(xy, nrow = 1L, ncol = 2L, dimnames = if (!is.null(nv)) list(NULL, nv) else NULL)
    }
  }
  is_df <- is.data.frame(xy)
  if (!is_df && !(is.matrix(xy) && is.numeric(xy) && ncol(xy) >= 2L)) {
    stop("`y` must be a vector input, data.frame, numeric matrix, or length-2 numeric vector `c(x, y)`.", call. = FALSE)
  }
  nms <- colnames(xy)
  if (is.null(nms) && !is_df) {
    if (ncol(xy) != 2L) {
      stop("`y` needs columns named `x` and `y`; only an unnamed 2-column matrix is read by position.", call. = FALSE)
    }
    xy_cols <- c(1L, 2L)
    if (bind) orig_cols <- list(x = as.double(xy[, 1L]), y = as.double(xy[, 2L]))
  } else if (!is.null(nms) && all(c("x", "y") %in% nms)) {
    if (sum(nms == "x") != 1L || sum(nms == "y") != 1L) {
      stop("`y` must have unique `x` and `y` column names.", call. = FALSE)
    }
    xy_cols <- c(match("x", nms), match("y", nms))
    if (bind) {
      orig_cols <- if (is_df) {
        unclass(xy)
      } else {
        structure(lapply(seq_len(ncol(xy)), function(k) unname(xy[, k])), names = nms)
      }
    }
  } else {
    stop(
      "`y` needs columns named `x` and `y`; only an unnamed 2-column matrix is read by position.",
      call. = FALSE
    )
  }
  xs <- .coord_double(if (is_df) xy[[xy_cols[1L]]] else xy[, xy_cols[1L], drop = TRUE])
  ys <- .coord_double(if (is_df) xy[[xy_cols[2L]]] else xy[, xy_cols[2L], drop = TRUE])

  out <- .with_rast_io(x, function(rh) {
    tr_sample_impl(
      rh,
      xs,
      ys,
      pos_crs_str,
      resampling,
      band_idx,
      ov_int,
      unscale,
      FALSE,
      FALSE,
      NULL
    )
  })
  assemble_df(out$bands, orig_cols, length(xs), "input column")
}

.is_na_only <- function(v) {
  is.na(v) & !is.nan(v)
}

.scalar_str <- function(v, arg, allow_null = FALSE) {
  if (allow_null && is.null(v)) {
    return("")
  }
  if (!is.character(v) || length(v) != 1L || is.na(v)) {
    stop(sprintf("`%s` must be a single non-missing character string.", arg), call. = FALSE)
  }
  v
}

.scalar_lgl <- function(v, arg) {
  if (!is.logical(v) || length(v) != 1L || is.na(v)) {
    stop(sprintf("`%s` must be `TRUE` or `FALSE`.", arg), call. = FALSE)
  }
  v
}

.resolve_single_vect_layer <- function(src, layer, arg_name = "x") {
  if (!is.null(layer)) {
    if (!is.character(layer) || length(layer) != 1L || is.na(layer) || !nzchar(trimws(layer))) {
      stop("`layer` must be `NULL` or a single non-empty character layer name.", call. = FALSE)
    }
  }
  out_v <- if (inherits(src, "terrio_vect")) src else tr_vector(src)
  v <- if (!is.null(layer)) tr_vector(out_v, layer = layer) else out_v
  explicit_layer <- .vect_layer_selected(v)
  all_layers <- .vect_handle(v)$layer_names()
  if (is.null(layer) && !explicit_layer && length(all_layers) > 1L) {
    stop(
      sprintf(
        "The dataset has %d layers (%s); choose one with `layer` (or `tr_vector(%s, layer = ...)`).",
        length(all_layers),
        paste(all_layers, collapse = ", "),
        arg_name
      ),
      call. = FALSE
    )
  }
  v
}

.warn_context <- new.env(parent = emptyenv())

.warn_large_in_memory <- function(bytes, fn_label) {
  limit <- getOption("terrio.warn_memory_bytes", 2 * 1024^3)
  if (is.numeric(bytes) && length(bytes) == 1L && is.finite(bytes) &&
      is.numeric(limit) && length(limit) == 1L && is.finite(limit) && bytes > limit) {
    gib <- bytes / 1024^3
    msg <- if (identical(.warn_context$caller, "tr_clip")) {
      sprintf(
        "tr_clip(mask = TRUE) will allocate about %.2f GiB in memory; use `tr_warp(..., cutline = ..., crop_to_cutline = TRUE, dst = \"...\")` to write to disk instead.",
        gib
      )
    } else {
      sprintf(
        "%s will allocate about %.2f GiB in memory without `dst`; pass `dst = \"...\"` to write to disk instead.",
        fn_label,
        gib
      )
    }
    warning(msg, call. = FALSE)
  }
}

.pack_write_options <- function(options, arg_name = "options") {
  .split_kv_options(options, arg_name)
}

.check_tile_size <- function(tile_size) {
  if (!is.null(tile_size) && (!is.numeric(tile_size) || length(tile_size) != 1L || !is.finite(tile_size) || tile_size <= 0 || tile_size > .Machine$integer.max || tile_size != floor(tile_size))) {
    stop("`tile_size` must be a positive integer or `NULL`.", call. = FALSE)
  }
}

.wrap_dst_rast <- function(h, dst) {
  if (is.null(dst)) {
    return(.new_terrio_rast(h))
  }
  p <- normalizePath(dst, mustWork = FALSE)
  .new_terrio_rast(h, path = p, lazy = TRUE, file_stamp = .file_stamp(p))
}

.check_dst_overwrite <- function(dst, overwrite) {
  if (!is.null(dst) && file.exists(dst) && !isTRUE(overwrite)) {
    stop(sprintf("File already exists: %s (set `overwrite = TRUE` to replace it).", dst), call. = FALSE)
  }
}
