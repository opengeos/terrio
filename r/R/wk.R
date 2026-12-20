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
as_wkb.terrio_vect <- function(handleable, ...) {
  wk::wkb(.vect_wkb_for_wk(handleable), crs = .vect_crs_for_wk(handleable))
}

#' @exportS3Method wk::wk_crs
wk_crs.terrio_vect <- function(x) {
  .vect_crs_for_wk(x)
}

#' @exportS3Method wk::wk_handle
wk_handle.terrio_vect <- function(handleable, handler, ...) {
  wk::wk_handle(
    wk::new_wk_wkb(.vect_wkb_for_wk(handleable), crs = .vect_crs_for_wk(handleable)),
    handler,
    ...
  )
}

# Any wk vector (wkb, wkt, xy, rct, crc, ...) becomes a geometry-only layer. Its
# CRS is passed to core as a full definition (WKT or PROJJSON), as wk gives it.
.wk_to_terrio_vect <- function(x) {
  if (!requireNamespace("wk", quietly = TRUE)) {
    stop("Package 'wk' is required.", call. = FALSE)
  }
  wkb <- unclass(wk::as_wkb(x))
  crs <- wk::wk_crs(x)
  crs_def <- if (is.null(crs)) "" else wk::wk_crs_proj_definition(crs, verbose = TRUE)
  if (length(crs_def) != 1L || is.na(crs_def)) crs_def <- ""
  .vect_from_wkb_and_df(
    wkb,
    data.frame(row.names = seq_along(wkb)),
    crs = crs_def,
    layer_name = "wk"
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
