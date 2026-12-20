# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

# Bridge to the 'wk' package (Suggests). The methods below register against wk's
# generics only when wk is loaded, so 'wk' stays optional. Geometries cross as ISO
# WKB, which core writes and reads; no geometry logic lives here.

# WKB of each feature, with a missing geometry as NULL (wk's missing value) rather
# than the zero-length raw vector core uses.
.vect_wkb_for_wk <- function(x) {
  wkb <- .vect_handle(x)$wkb_list()
  wkb[lengths(wkb) == 0L] <- list(NULL)
  wkb
}

# The CRS as WKT (falling back to PROJJSON / PROJ4 for custom CRSs without WKT),
# or NULL when the layer has none (wk's "no CRS").
.vect_crs_for_wk <- function(x) {
  crs_info <- tr_crs(x)
  if (isTRUE(crs_info$is_empty)) {
    NULL
  } else if (nzchar(crs_info$wkt)) {
    crs_info$wkt
  } else if (nzchar(crs_info$projjson)) {
    crs_info$projjson
  } else if (nzchar(crs_info$proj4)) {
    crs_info$proj4
  } else {
    NULL
  }
}

#' @exportS3Method wk::as_wkb
as_wkb.terrio_vect <- function(x, ...) {
  wk::wkb(.vect_wkb_for_wk(x), crs = .vect_crs_for_wk(x))
}

#' @exportS3Method wk::wk_crs
wk_crs.terrio_vect <- function(x) {
  .vect_crs_for_wk(x)
}

#' @exportS3Method wk::wk_handle
wk_handle.terrio_vect <- function(handleable, handler, ...) {
  wk::wk_handle(as_wkb.terrio_vect(handleable), handler, ...)
}

# Any wk vector (wkb, wkt, xy, rct, crc, ...) becomes a layer (geometry-only
# unless `attrs` is supplied). Its CRS is passed to core as a full definition
# (WKT or PROJJSON), as wk gives it.
.wk_to_terrio_vect <- function(x, attrs = NULL, layer_name = "wk", crs_override = NULL) {
  if (!requireNamespace("wk", quietly = TRUE)) {
    stop("Package 'wk' is required.", call. = FALSE)
  }
  wkb <- unclass(wk::as_wkb(x))
  attr_df <- if (is.null(attrs)) {
    data.frame(row.names = seq_along(wkb))
  } else {
    df <- as.data.frame(attrs, stringsAsFactors = FALSE)
    if (ncol(df) > 0L && nrow(df) != length(wkb)) {
      stop("`nrow(attrs)` must match `length(x)` when constructing features.", call. = FALSE)
    }
    df
  }
  crs_def <- if (!is.null(crs_override)) {
    as.character(crs_override)[1L]
  } else {
    crs <- wk::wk_crs(x)
    # In wk, verbose = TRUE returns full WKT/PROJ text rather than a short authority code (does not print).
    def <- if (is.null(crs) || inherits(crs, "wk_crs_inherit")) "" else wk::wk_crs_proj_definition(crs, verbose = TRUE)
    if (length(def) != 1L || is.na(def)) "" else def
  }
  .vect_from_wkb_and_df(
    wkb,
    attr_df,
    crs = crs_def,
    layer_name = layer_name
  )
}

#' @export
as_terrio.wk_vctr <- function(x, ...) {
  .wk_to_terrio_vect(x)
}

#' @export
as_terrio.wk_rcrd <- function(x, ...) {
  .wk_to_terrio_vect(x)
}
