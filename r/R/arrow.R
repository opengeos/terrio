# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

#' Columnar GeoArrow C Data Stream and IPC Interoperability
#'
#' Exports the active layer of a `terrio_vect` as an Apache Arrow C Data Stream
#' (`"nanoarrow_array_stream"` when optional `nanoarrow` is installed) or a
#' serialized Arrow IPC stream (`raw`), and imports Arrow streams or IPC
#' buffers back into `terrio_vect` via `terrio::arrow`. GeoArrow extension
#' metadata (`geoarrow.wkb` or native `geoarrow.*`) and PROJJSON CRS metadata
#' are preserved.
#'
#' @param x A `terrio_vect` for `tr_to_arrow()`; a `"nanoarrow_array_stream"`,
#'   `raw` Arrow IPC/Feather2 buffer, or any object convertible with
#'   `nanoarrow::as_nanoarrow_array_stream()` for `tr_from_arrow()`. Importing a
#'   `"nanoarrow_array_stream"` consumes (releases) the stream in place.
#' @param geometry_encoding Geometry encoding: `"wkb"` (default, `geoarrow.wkb`)
#'   or `"geoarrow"` (native GeoArrow coordinates).
#' @param coordinates Coordinate layout for native `"geoarrow"` encoding:
#'   `"separated"` (default) or `"interleaved"`.
#' @param geometry_column Name of the geometry column (default `"geometry"`).
#' @param fid_column Optional name of a feature ID column to include on export.
#' @param format Output format for `tr_to_arrow()`: `"stream"` (default,
#'   returns a `"nanoarrow_array_stream"`) or `"ipc"` (returns `raw` Arrow IPC
#'   stream bytes without requiring `nanoarrow`).
#' @param layer Optional output layer name for `tr_from_arrow()`.
#' @param crs Optional CRS string (`"EPSG:4326"`, WKT, PROJ, PROJJSON, or a
#'   `.prj` path) overriding any CRS in the GeoArrow metadata.
#' @return
#' - `tr_to_arrow()`: A `"nanoarrow_array_stream"` or `raw` Arrow IPC vector.
#' - `tr_from_arrow()`: An in-memory `terrio_vect` (reporting the `"GeoJSON"`
#'   in-memory fallback driver; save the path returned by [tr_write()] or
#'   reopen it with [tr_vector()] before calling `saveRDS()`).
#' @export
#' @examples
#' v <- tr_vector(c("POINT (1 2)", "POINT (3 4)"),
#'                attrs = data.frame(id = 1:2), crs = "EPSG:4326")
#' ipc <- tr_to_arrow(v, format = "ipc")
#' v2 <- tr_from_arrow(ipc)
#' dim(v2)
.validate_arrow_export_args <- function(
    x,
    geometry_encoding = c("wkb", "geoarrow"),
    coordinates = c("separated", "interleaved"),
    geometry_column = "geometry",
    fid_column = NULL) {
  if (!inherits(x, "terrio_vect")) {
    stop("`x` must be a `terrio_vect`.", call. = FALSE)
  }
  geometry_encoding <- match.arg(geometry_encoding)
  coordinates <- match.arg(coordinates)
  if (!is.character(geometry_column) || length(geometry_column) != 1L || is.na(geometry_column) || !nzchar(geometry_column)) {
    stop("`geometry_column` must be a single non-empty character string.", call. = FALSE)
  }
  gcol <- geometry_column
  if (is.null(fid_column)) {
    fcol <- ""
  } else {
    if (!is.character(fid_column) || length(fid_column) != 1L || is.na(fid_column) || !nzchar(fid_column)) {
      stop("`fid_column` must be `NULL` or a single non-empty character string.", call. = FALSE)
    }
    if (identical(fid_column, gcol)) {
      stop("`fid_column` and `geometry_column` must have distinct names.", call. = FALSE)
    }
    fcol <- fid_column
  }
  attr_nms <- names(x)
  if (gcol %in% attr_nms) {
    stop(sprintf("`geometry_column` ('%s') collides with an existing attribute column.", gcol), call. = FALSE)
  }
  if (nzchar(fcol) && fcol %in% attr_nms) {
    stop(sprintf("`fid_column` ('%s') collides with an existing attribute column.", fcol), call. = FALSE)
  }
  list(
    geometry_encoding = geometry_encoding,
    coordinates = coordinates,
    geometry_column = gcol,
    fid_column = fcol
  )
}

tr_to_arrow <- function(
    x,
    geometry_encoding = c("wkb", "geoarrow"),
    coordinates = c("separated", "interleaved"),
    geometry_column = "geometry",
    fid_column = NULL,
    format = c("stream", "ipc")) {
  args <- .validate_arrow_export_args(x, geometry_encoding, coordinates, geometry_column, fid_column)
  format <- match.arg(format)

  if (identical(format, "ipc")) {
    return(tr_vect_to_arrow_ipc_impl(
      .vect_handle(x), args$geometry_encoding, args$coordinates, args$geometry_column, args$fid_column
    ))
  }
  if (!requireNamespace("nanoarrow", quietly = TRUE)) {
    stop("Package 'nanoarrow' is required for `format = \"stream\"`; use `format = \"ipc\"` or install 'nanoarrow'.", call. = FALSE)
  }
  stream <- nanoarrow::nanoarrow_allocate_array_stream()
  tr_vect_to_arrow_stream_impl(
    .vect_handle(x), stream, args$geometry_encoding, args$coordinates, args$geometry_column, args$fid_column
  )
  stream
}

#' @rdname tr_to_arrow
#' @export
tr_from_arrow <- function(x, layer = NULL, crs = NULL) {
  if (is.null(layer)) {
    lyr <- ""
  } else {
    if (!is.character(layer) || length(layer) != 1L || is.na(layer)) {
      stop("`layer` must be `NULL` or a single non-missing character string.", call. = FALSE)
    }
    lyr <- layer
  }
  if (is.null(crs)) {
    crs_str <- ""
  } else {
    if (!is.character(crs) || length(crs) != 1L || is.na(crs)) {
      stop("`crs` must be `NULL` or a single non-missing character string.", call. = FALSE)
    }
    crs_str <- crs
  }

  if (is.raw(x)) {
    return(.new_terrio_vect(tr_vect_from_arrow_ipc_impl(x, lyr, crs_str)))
  }
  if (inherits(x, "nanoarrow_array_stream")) {
    if (!requireNamespace("nanoarrow", quietly = TRUE)) {
      stop(
        "Package 'nanoarrow' is required to import a `nanoarrow_array_stream`; pass `raw` IPC bytes or install 'nanoarrow'.",
        call. = FALSE
      )
    }
    if (!isTRUE(nanoarrow::nanoarrow_pointer_is_valid(x))) {
      stop("Arrow array stream has already been released or is invalid.", call. = FALSE)
    }
    return(.new_terrio_vect(tr_vect_from_arrow_stream_impl(x, lyr, crs_str)))
  }
  if (requireNamespace("nanoarrow", quietly = TRUE)) {
    stream <- nanoarrow::as_nanoarrow_array_stream(x)
    if (!inherits(stream, "nanoarrow_array_stream") || !isTRUE(nanoarrow::nanoarrow_pointer_is_valid(stream))) {
      stop("Arrow array stream has already been released or is invalid.", call. = FALSE)
    }
    return(.new_terrio_vect(tr_vect_from_arrow_stream_impl(stream, lyr, crs_str)))
  }
  stop(
    sprintf("Cannot import object of class '%s' as Arrow; pass `raw` IPC bytes or install 'nanoarrow'.", class(x)[1L]),
    call. = FALSE
  )
}

#' @exportS3Method nanoarrow::as_nanoarrow_array_stream
as_nanoarrow_array_stream.terrio_vect <- function(x, ..., schema = NULL, format = "stream") {
  if (!identical(format, "stream")) {
    stop(
      "`as_nanoarrow_array_stream()` only supports `format = \"stream\"`; use `tr_to_arrow(x, format = \"ipc\")` for raw IPC bytes.",
      call. = FALSE
    )
  }
  stream <- tr_to_arrow(x, ..., format = "stream")
  if (!is.null(schema)) {
    return(tryCatch(
      nanoarrow::as_nanoarrow_array_stream(stream, schema = nanoarrow::as_nanoarrow_schema(schema)),
      error = function(e) {
        try(stream$release(), silent = TRUE)
        stop(e)
      }
    ))
  }
  stream
}

#' @exportS3Method nanoarrow::infer_nanoarrow_schema
infer_nanoarrow_schema.terrio_vect <- function(
    x,
    ...,
    geometry_encoding = c("wkb", "geoarrow"),
    coordinates = c("separated", "interleaved"),
    geometry_column = "geometry",
    fid_column = NULL,
    format = "stream") {
  if (...length() > 0L) {
    stop("Unused arguments in `infer_nanoarrow_schema()`.", call. = FALSE)
  }
  if (!identical(format, "stream")) {
    stop("`infer_nanoarrow_schema()` only supports `format = \"stream\"`.", call. = FALSE)
  }
  args <- .validate_arrow_export_args(x, geometry_encoding, coordinates, geometry_column, fid_column)
  schema <- nanoarrow::nanoarrow_allocate_schema()
  tr_vect_arrow_schema_impl(
    .vect_handle(x), schema, args$geometry_encoding, args$coordinates, args$geometry_column, args$fid_column
  )
  schema
}

#' @export
as_terrio.nanoarrow_array_stream <- function(x, ...) {
  tr_from_arrow(x, ...)
}
