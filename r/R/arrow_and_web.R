# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

#' Bidirectional Apache Arrow C Stream Interoperability
#'
#' `tr_arrow_stream()` exports a `terrio_vect` layer as a chunked Apache Arrow C
#' Data Stream (`ArrowArrayStream`) carrying `ARROW:extension:name = "geoarrow.wkb"`
#' and PROJJSON CRS metadata, without any Rust Arrow crate dependencies. When
#' `nanoarrow` is installed, returns a `"nanoarrow_array_stream"`; otherwise
#' returns a self-managed `"terrio_arrow_stream"` external pointer compatible
#' with `arrow::RecordBatchReader$import_from_c()`.
#'
#' `tr_from_arrow()` imports supported R Arrow stream and tabular wrapper
#' classes — `"terrio_arrow_stream"`, `"nanoarrow_array_stream"`, `arrow`
#' `RecordBatchReader`, `Table`, `RecordBatch`, `Dataset`, `Scanner`, and
#' `arrow_dplyr_query` (plus any object convertible via
#' `nanoarrow::as_nanoarrow_array_stream()` when optional `nanoarrow` is
#' installed; arbitrary unclassed external pointers are not accepted without
#' `nanoarrow`) — into a `terrio_vect`, supporting `geoarrow.wkb`, `ogc.wkb`,
#' `geoarrow.wkt`, and `geoarrow.point` (`struct` and `fixed_size_list`)
#' geometries, dictionary columns, sliced array offsets, and exact bounding-box
#' filtering.
#'
#' @param x A `terrio_vect` (for `tr_arrow_stream()`) or a supported Arrow
#'   stream/tabular wrapper object (for `tr_from_arrow()`; see Description).
#' @param ... Additional arguments passed to methods.
#' @param batch_size Maximum features per emitted record batch (default
#'   `65536L`; batches also split automatically at 256 MiB per variable-width
#'   column).
#' @return
#' - `tr_arrow_stream()`: A `"nanoarrow_array_stream"` or `"terrio_arrow_stream"`
#'   external pointer.
#' - `tr_from_arrow()`: A `terrio_vect`.
#' @export
#' @examples
#' v <- tr_vect(data.frame(x = c(-99, -98), y = c(19, 20), id = 1:2), crs = "EPSG:4326")
#' s <- tr_arrow_stream(v, batch_size = 1L)
#' v2 <- tr_from_arrow(s)
#' dim(v2)
tr_arrow_stream <- function(x, ..., batch_size = 65536L) {
  if (!inherits(x, "terrio_vect")) {
    stop("`tr_arrow_stream()` expects a `terrio_vect` object.", call. = FALSE)
  }
  if (requireNamespace("nanoarrow", quietly = TRUE)) {
    stream <- nanoarrow::nanoarrow_allocate_array_stream()
    tr_vect_export_arrow_stream_impl(.vect_handle(x), stream, as.integer(batch_size)[1L], FALSE, "")
    return(stream)
  }
  stream <- tr_alloc_arrow_stream_impl()
  tr_vect_export_arrow_stream_impl(.vect_handle(x), stream, as.integer(batch_size)[1L], FALSE, "")
  stream
}

#' @rdname tr_arrow_stream
#' @param geom_col Optional explicit geometry column name (auto-detected from
#'   GeoArrow extension metadata or standard names when `NULL`).
#' @param crs Optional CRS override string (`"EPSG:XXXX"`, WKT, PROJ, PROJJSON).
#' @param bbox Optional bounding-box filter `c(xmin, ymin, xmax, ymax)` or
#'   `terrio_ext` (supports antimeridian wraparound `xmin > xmax`).
#' @param drop_cols Optional character vector of column names to exclude.
#' @param unsupported Policy for nested/unsupported non-geometry Arrow columns
#'   (such as list/map/struct columns in Overture Maps): `"warn"` (default,
#'   drops unsupported columns with one classed warning
#'   `"terrio_unsupported_columns"`) or `"error"`.
#' @param layer Output layer name (default `"arrow"`).
#' @export
tr_from_arrow <- function(
    x,
    geom_col = NULL,
    crs = NULL,
    bbox = NULL,
    drop_cols = character(),
    unsupported = c("warn", "error"),
    layer = "arrow",
    ...) {
  unsupported <- match.arg(unsupported)
  strict <- identical(unsupported, "error")
  gcol <- if (is.null(geom_col)) "" else as.character(geom_col)[1L]
  crs_ov <- if (is.null(crs)) "" else as.character(crs)[1L]
  bbox_vec <- .normalize_filter_bbox(bbox)

  stream_xptr <- if (inherits(x, "terrio_arrow_stream")) {
    x
  } else if (inherits(x, "nanoarrow_array_stream")) {
    dst <- tr_alloc_arrow_stream_impl()
    tr_move_arrow_stream_impl(x, dst)
    dst
  } else if (inherits(x, "RecordBatchReader")) {
    dst <- tr_alloc_arrow_stream_impl()
    x$export_to_c(dst)
    dst
  } else if (inherits(x, c("ArrowTabular", "Table", "RecordBatch", "Dataset", "Scanner", "arrow_dplyr_query"))) {
    if (!requireNamespace("arrow", quietly = TRUE)) {
      stop("Package 'arrow' is required to import Arrow tabular/dataset objects.", call. = FALSE)
    }
    reader <- arrow::as_record_batch_reader(x)
    dst <- tr_alloc_arrow_stream_impl()
    reader$export_to_c(dst)
    dst
  } else if (requireNamespace("nanoarrow", quietly = TRUE)) {
    na_stream <- nanoarrow::as_nanoarrow_array_stream(x)
    dst <- tr_alloc_arrow_stream_impl()
    tr_move_arrow_stream_impl(na_stream, dst)
    dst
  } else {
    stop(
      sprintf("Cannot convert object of class '%s' to an ArrowArrayStream.", class(x)[1L]),
      call. = FALSE
    )
  }

  res <- tr_vect_import_arrow_stream_impl(
    stream_xptr,
    gcol,
    crs_ov,
    bbox_vec,
    as.character(drop_cols),
    strict,
    as.character(layer)[1L]
  )
  if (length(res$dropped_columns) > 0L) {
    msg <- sprintf(
      "Dropped %d unsupported nested Arrow column(s): %s",
      length(res$dropped_columns),
      paste(res$dropped_columns, collapse = ", ")
    )
    warning(warningCondition(msg, class = "terrio_unsupported_columns", dropped = res$dropped_columns))
  }
  .new_terrio_vect(.savvy_wrap_TrVect(res$vect))
}

# ── Delayed S3 Methods for `nanoarrow` and `arrow` (Registered in `.onLoad`) ──

as_nanoarrow_array_stream.terrio_vect <- function(x, ..., schema = NULL) {
  stream <- nanoarrow::nanoarrow_allocate_array_stream()
  tr_vect_export_arrow_stream_impl(.vect_handle(x), stream, 65536L, FALSE, "")
  if (!is.null(schema)) {
    batches <- nanoarrow::collect_array_stream(stream)
    return(nanoarrow::basic_array_stream(batches, schema = schema))
  }
  stream
}

infer_nanoarrow_schema.terrio_vect <- function(x, ...) {
  stream <- as_nanoarrow_array_stream.terrio_vect(x)
  on.exit(try(stream$release(), silent = TRUE), add = TRUE)
  stream$get_schema()
}

as_record_batch_reader.terrio_vect <- function(x, ...) {
  if (!requireNamespace("arrow", quietly = TRUE)) {
    stop("Package 'arrow' is required for `as_record_batch_reader()`.", call. = FALSE)
  }
  .cap_arrow_threads_for_cran()
  stream <- tr_alloc_arrow_stream_impl()
  tr_vect_export_arrow_stream_impl(.vect_handle(x), stream, 65536L, FALSE, "")
  arrow::RecordBatchReader$import_from_c(stream)
}

as_arrow_table.terrio_vect <- function(x, ...) {
  reader <- as_record_batch_reader.terrio_vect(x, ...)
  reader$read_table()
}

as_record_batch.terrio_vect <- function(x, ...) {
  if (!requireNamespace("arrow", quietly = TRUE)) {
    stop("Package 'arrow' is required for `as_record_batch()`.", call. = FALSE)
  }
  arrow::as_record_batch(as_arrow_table.terrio_vect(x, ...))
}

#' @export
as_terrio.terrio_arrow_stream <- function(x, ...) {
  tr_from_arrow(x, ...)
}

#' @export
as_terrio.nanoarrow_array_stream <- function(x, ...) {
  tr_from_arrow(x, ...)
}

#' @export
as_terrio.RecordBatchReader <- function(x, ...) {
  tr_from_arrow(x, ...)
}

#' @export
as_terrio.ArrowTabular <- function(x, ...) {
  tr_from_arrow(x, ...)
}

#' @export
as_terrio.Dataset <- function(x, ...) {
  tr_from_arrow(x, ...)
}

#' @export
as_terrio.Scanner <- function(x, ...) {
  tr_from_arrow(x, ...)
}

#' @export
as_terrio.arrow_dplyr_query <- function(x, ...) {
  tr_from_arrow(x, ...)
}

.cap_arrow_threads_for_cran <- function() {
  chk <- Sys.getenv("_R_CHECK_LIMIT_CORES_", "")
  if (nzchar(chk) && !tolower(chk) %in% c("false", "0") && requireNamespace("arrow", quietly = TRUE)) {
    try(
      {
        if (arrow::cpu_count() > 2L) arrow::set_cpu_count(2L)
        if (arrow::io_thread_count() > 2L) arrow::set_io_thread_count(2L)
      },
      silent = TRUE
    )
  }
}

# ── Zero-Rust-Crate GeoParquet v1.1 Bridge via `arrow` (`Suggests:`) ─────────

.is_parquet_path <- function(path) {
  is.character(path) && length(path) == 1L && !is.na(path) &&
    grepl("\\.(geo)?parquet$", trimws(path), ignore.case = TRUE)
}

.choose_covering_bbox_col <- function(existing_names, geom_col) {
  if (!("bbox" %in% existing_names) && !identical(geom_col, "bbox")) {
    return("bbox")
  }
  cand <- paste0(geom_col, "_bbox")
  k <- 1L
  while (cand %in% existing_names || identical(cand, geom_col)) {
    cand <- sprintf("%s_bbox_%d", geom_col, k)
    k <- k + 1L
  }
  cand
}

.write_geoparquet_arrow <- function(
    v,
    path,
    write_bbox = TRUE,
    compression = "zstd",
    chunk_size = 65536L) {
  if (!requireNamespace("arrow", quietly = TRUE) || !isTRUE(arrow::arrow_with_parquet())) {
    stop(
      "GeoParquet (`.parquet`) output requires package 'arrow' built with Parquet support ",
      "(`install.packages('arrow')`).",
      call. = FALSE
    )
  }
  .cap_arrow_threads_for_cran()
  vh <- .vect_handle(v)
  geom_col <- tr_vect_choose_geom_col_impl(vh)
  bbox_col <- if (isTRUE(write_bbox)) {
    .choose_covering_bbox_col(names(v), geom_col)
  } else {
    ""
  }
  geo_json <- tr_geoparquet_meta_build_impl(vh, geom_col, bbox_col)

  stream <- tr_alloc_arrow_stream_impl()
  tr_vect_export_arrow_stream_impl(vh, stream, as.integer(chunk_size)[1L], nzchar(bbox_col), bbox_col)
  reader <- arrow::RecordBatchReader$import_from_c(stream)
  tab <- reader$read_table()

  md <- tab$metadata
  if (is.null(md)) md <- list()
  md$r <- NULL
  md$geo <- geo_json
  tab <- tab$ReplaceSchemaMetadata(md)

  comp <- if (is.null(compression) || !nzchar(compression)) "zstd" else tolower(compression)
  arrow::write_parquet(tab, path, compression = comp, chunk_size = as.integer(chunk_size)[1L])
  invisible(path)
}

.read_geoparquet_arrow <- function(
    path,
    bbox = NULL,
    col_select = NULL,
    keep_bbox = FALSE,
    crs = "",
    unsupported = c("warn", "error"),
    source_name = NULL) {
  unsupported <- match.arg(unsupported)
  if (!requireNamespace("arrow", quietly = TRUE)) {
    stop(
      "Reading GeoParquet (`.parquet`) requires package 'arrow' (`install.packages('arrow')`).",
      call. = FALSE
    )
  }
  if (!isTRUE(arrow::arrow_with_parquet())) {
    stop("Installed 'arrow' build lacks Parquet support (`arrow::arrow_with_parquet()` is FALSE).", call. = FALSE)
  }
  .cap_arrow_threads_for_cran()

  bbox_vec <- .normalize_filter_bbox(bbox)
  has_ds <- isTRUE(arrow::arrow_with_dataset())

  if (has_ds) {
    ds <- arrow::open_dataset(path, format = "parquet")
    schema_obj <- ds$schema
  } else {
    pfr <- arrow::ParquetFileReader$create(path)
    schema_obj <- pfr$GetSchema()
  }
  raw_geo <- schema_obj$metadata$geo
  all_fields <- names(schema_obj)

  primary_col <- ""
  crs_override <- if (nzchar(crs)) as.character(crs)[1L] else ""
  cov_bbox_col <- ""

  if (is.character(raw_geo) && length(raw_geo) == 1L && nzchar(raw_geo)) {
    meta <- tr_geoparquet_meta_parse_impl(raw_geo)
    primary_col <- meta$primary_column
    cov_bbox_col <- meta$bbox_col
    if (!nzchar(crs_override)) {
      crs_override <- meta$crs_override
    }
  }

  drop_cols <- character()
  if (!isTRUE(keep_bbox) && nzchar(cov_bbox_col)) {
    drop_cols <- c(drop_cols, cov_bbox_col)
  }

  proj_cols <- if (!is.null(col_select)) {
    geom_req <- if (nzchar(primary_col)) primary_col else intersect(c("geometry", "geom", "wkb_geometry", "wkt_geometry", "Shape"), all_fields)
    bbox_req <- if (isTRUE(keep_bbox) && nzchar(cov_bbox_col)) cov_bbox_col else character()
    intersect(unique(c(as.character(col_select), geom_req, bbox_req)), all_fields)
  } else {
    NULL
  }

  reader <- if (has_ds) {
    # Conservative antimeridian-safe covering.bbox row-group pushdown (exact Rust WKB refilter always runs after)
    filter_expr <- NULL
    if (length(bbox_vec) == 4L && nzchar(cov_bbox_col) && (cov_bbox_col %in% all_fields) && bbox_vec[1L] <= bbox_vec[3L]) {
      filter_expr <- tryCatch(
        {
          b <- arrow::Expression$field_ref(cov_bbox_col)
          ((b[["xmin"]] > b[["xmax"]]) | (b[["xmin"]] <= bbox_vec[3L] & b[["xmax"]] >= bbox_vec[1L])) &
            (b[["ymin"]] <= bbox_vec[4L] & b[["ymax"]] >= bbox_vec[2L])
        },
        error = function(e) NULL
      )
    }

    build_scanner_reader <- function(flt) {
      scan_args <- list(dataset = ds)
      if (!is.null(proj_cols)) scan_args$columns <- proj_cols
      if (!is.null(flt)) scan_args$filter <- flt
      do.call(arrow::Scanner$create, scan_args)$ToRecordBatchReader()
    }

    tryCatch(
      build_scanner_reader(filter_expr),
      error = function(e) {
        tryCatch(
          build_scanner_reader(NULL),
          error = function(e2) {
            tab <- arrow::read_parquet(path, col_select = proj_cols, as_data_frame = FALSE)
            arrow::as_record_batch_reader(tab)
          }
        )
      }
    )
  } else {
    tab <- arrow::read_parquet(path, col_select = proj_cols, as_data_frame = FALSE)
    arrow::as_record_batch_reader(tab)
  }

  name_key <- if (!is.null(source_name) && is.character(source_name) && nzchar(source_name[1L])) {
    source_name[1L]
  } else if (is.character(path) && length(path) == 1L) {
    path
  } else {
    "geoparquet"
  }

  tr_from_arrow(
    reader,
    geom_col = if (nzchar(primary_col)) primary_col else NULL,
    crs = if (nzchar(crs_override)) crs_override else NULL,
    bbox = if (length(bbox_vec) == 4L) bbox_vec else NULL,
    drop_cols = drop_cols,
    unsupported = unsupported,
    layer = tools::file_path_sans_ext(basename(name_key))
  )
}

# ── `arrow::FileSystem` Cloud Adapter + CRAN-Pure Web Primitives ─────────────

#' Create a Cloud Range-Reader from an 'arrow' FileSystem (`S3` / `GCS` / Local)
#'
#' Wraps an `arrow::FileSystem` (`arrow::s3_bucket()`, `arrow::gs_bucket()`,
#' `arrow::SubTreeFileSystem`, or `arrow::LocalFileSystem`) into a zero-TLS
#' random-access source accepted directly by [tr_rast()], [tr_tiles()],
#' [tr_rast_zarr_remote()], and [tr_vect()] (for random-access `FlatGeobuf`
#' `.fgb` and `GeoParquet` `.parquet` objects; for other vector formats, read
#' bytes or open local files via the standard [tr_vect()] workflow).
#'
#' @param fs An `arrow::FileSystem` object.
#' @param path Object key or path inside `fs`.
#' @return An object of class `"terrio_arrow_source"` carrying `path`,
#'   `file_size`, `fetch_fn`, and `fetch_obj_fn`.
#' @export
#' @examples
#' if (requireNamespace("arrow", quietly = TRUE)) {
#'   r <- tr_rast(matrix(as.double(1:64), 8, 8), crs = "EPSG:4326")
#'   tf <- tempfile(fileext = ".tif")
#'   tr_write(r, tf, cog = TRUE)
#'   fs <- arrow::LocalFileSystem$create()
#'   src <- tr_arrow_fetcher(fs, tf)
#'   r2 <- tr_rast(src)
#'   dim(r2)
#'   unlink(tf)
#' }
tr_arrow_fetcher <- function(fs, path) {
  if (!requireNamespace("arrow", quietly = TRUE)) {
    stop("Package 'arrow' is required for `tr_arrow_fetcher()`.", call. = FALSE)
  }
  if (!inherits(fs, "FileSystem")) {
    stop("`fs` must inherit from `arrow::FileSystem` (e.g. `arrow::s3_bucket()`).", call. = FALSE)
  }
  clean_path <- as.character(path)[1L]

  read_file_range <- function(target_path, offset, length) {
    if (!is.finite(offset) || offset < 0 || !is.finite(length) || length < 0) {
      stop("Invalid negative or non-finite byte range requested.", call. = FALSE)
    }
    if (length == 0) return(raw(0))
    f <- fs$OpenInputFile(target_path)
    on.exit(try(f$close(), silent = TRUE), add = TRUE)
    fsize <- as.double(f$GetSize())
    if (offset >= fsize) return(raw(0))
    n_req <- min(floor(length), fsize - floor(offset))
    buf <- f$ReadAt(floor(offset), n_req)
    raw_out <- buf$data()
    if (length(raw_out) != as.integer(n_req)) {
      stop(
        sprintf("Short ReadAt on '%s' (expected %.0f bytes, got %d).", target_path, n_req, length(raw_out)),
        call. = FALSE
      )
    }
    raw_out
  }

  probe_size <- tryCatch(
    {
      f0 <- fs$OpenInputFile(clean_path)
      on.exit(try(f0$close(), silent = TRUE), add = TRUE)
      as.double(f0$GetSize())
    },
    error = function(e) NA_real_
  )

  fetch_obj <- function(key, kind, offset, length) {
    base_clean <- sub("/+$", "", clean_path)
    key_clean <- sub("^/+", "", as.character(key)[1L])
    obj_path <- if (nzchar(key_clean)) paste0(base_clean, "/", key_clean) else base_clean

    f <- tryCatch(
      fs$OpenInputFile(obj_path),
      error = function(e) {
        is_not_found <- tryCatch(
          {
            fi <- fs$GetFileInfo(obj_path)
            length(fi) >= 1L && identical(as.integer(fi[[1L]]$type), 0L)
          },
          error = function(e_info) FALSE
        )
        msg <- conditionMessage(e)
        if (isTRUE(is_not_found) || grepl("ENOENT|NotFound|No such file|does not exist|404|cannot open", msg, ignore.case = TRUE)) {
          return(NULL)
        }
        stop(e)
      }
    )
    if (is.null(f)) return(NULL)
    on.exit(try(f$close(), silent = TRUE), add = TRUE)
    fsize <- as.double(f$GetSize())

    if (identical(kind, "whole")) {
      if (fsize == 0) return(raw(0))
      return(f$ReadAt(0, fsize)$data())
    }
    if (identical(kind, "suffix")) {
      n_req <- min(floor(length), fsize)
      return(f$ReadAt(fsize - n_req, n_req)$data())
    }
    if (offset >= fsize) return(raw(0))
    n_req <- min(floor(length), fsize - floor(offset))
    f$ReadAt(floor(offset), n_req)$data()
  }

  structure(
    list(
      fs = fs,
      path = clean_path,
      file_size = probe_size,
      fetch_fn = function(offset, length) read_file_range(clean_path, offset, length),
      fetch_obj_fn = fetch_obj
    ),
    class = "terrio_arrow_source"
  )
}

#' Encode Small Spatial Payloads as `data:` URIs or Serve In-Memory HTTP Ranges
#'
#' `tr_data_uri()` encodes a `raw` buffer, `terrio_vect` (as GeoJSON), or
#' `terrio_rast` (as PNG overview) into a self-contained RFC 2397 `data:` URI
#' using a native Rust Base64 encoder (with a pre-encoding `max_bytes` safety
#' cap, default 2 MiB). Note that `data:` URIs do not support HTTP Range
#' requests; for `PMTiles` or `COG` streaming in Shiny, `httpuv`, or MapLibre GL
#' JS, use `tr_range_handler()`.
#'
#' `tr_range_handler()` wraps an **in-memory** `raw` vector (or `terrio` object
#' serialized to `raw`) in a zero-dependency HTTP `Range` request handler
#' closure `function(req)` returning an `httpuv`-compatible response list with
#' HTTP `200`, `206 Partial Content`, `304 Not Modified`, `416 Range Not
#' Satisfiable`, `HEAD`, `OPTIONS`, strong full-content `ETag`, `Vary: Range`, and CORS
#' `Access-Control-Expose-Headers` required by MapLibre's `pmtiles://` and
#' `cog://` protocols. File paths are intentionally rejected to eliminate any
#' filesystem path-traversal surface.
#'
#' @param x A `raw` byte vector, `terrio_vect`, or `terrio_rast`.
#' @param mime Optional MIME type (e.g. `"application/geo+json"`,
#'   `"image/png"`, `"application/vnd.pmtiles"`). Inferred when `NULL`.
#' @param max_bytes Maximum allowed pre-encoding payload size in bytes for
#'   `tr_data_uri()` (default `2 * 1024^2` = 2 MiB).
#' @param ... Forwarded to [tr_preview()] when `x` is a `terrio_rast` in
#'   `tr_data_uri()`.
#' @return
#' - `tr_data_uri()`: A length-1 character string `"data:<mime>;base64,..."`.
#' - `tr_range_handler()`: A `function(req)` returning `list(status, headers, body)`.
#' @export
#' @examples
#' v <- tr_vect("POINT (-99.13 19.43)", crs = "EPSG:4326")
#' uri <- tr_data_uri(v)
#' substr(uri, 1, 36)
#'
#' raw_fgb <- tr_write_bytes(v, "pt.fgb", driver = "FlatGeobuf")
#' handler <- tr_range_handler(raw_fgb)
#' resp <- handler(list(REQUEST_METHOD = "GET", HTTP_RANGE = "bytes=0-15"))
#' resp$status
#' length(resp$body)
tr_data_uri <- function(x, mime = NULL, max_bytes = 2 * 1024^2, ...) {
  if (inherits(x, "terrio_vect")) {
    bytes <- tr_write_bytes(x, "feature.geojson", driver = "GeoJSON")
    if (is.null(mime)) mime <- "application/geo+json"
  } else if (inherits(x, "terrio_rast")) {
    prev <- tr_preview(x, ...)
    bytes <- tr_write_bytes(prev, "preview.png", driver = "PNG")
    if (is.null(mime)) mime <- "image/png"
  } else if (is.raw(x)) {
    bytes <- x
    if (is.null(mime)) mime <- "application/octet-stream"
  } else {
    stop("`tr_data_uri()` accepts a `raw` vector, `terrio_vect`, or `terrio_rast`.", call. = FALSE)
  }

  if (length(bytes) > max_bytes) {
    stop(
      sprintf(
        "Payload size (%d bytes) exceeds `max_bytes` (%.0f bytes); use `tr_range_handler()` for large assets.",
        length(bytes),
        max_bytes
      ),
      call. = FALSE
    )
  }
  b64 <- tr_base64_encode_impl(bytes)
  paste0("data:", as.character(mime)[1L], ";base64,", b64)
}

#' @rdname tr_data_uri
#' @param content_type HTTP `Content-Type` header for `tr_range_handler()`.
#' @export
tr_range_handler <- function(x, content_type = NULL) {
  if (is.character(x)) {
    stop(
      "`tr_range_handler()` accepts only in-memory `raw` bytes or `terrio` objects (never file paths).",
      call. = FALSE
    )
  }
  if (inherits(x, "terrio_rast")) {
    payload <- tr_write_bytes(x, "memory.tif", cog = TRUE)
    ctype <- content_type %||% "image/tiff"
  } else if (inherits(x, "terrio_vect")) {
    payload <- tr_write_bytes(x, "memory.fgb", driver = "FlatGeobuf")
    ctype <- content_type %||% "application/octet-stream"
  } else if (is.raw(x)) {
    payload <- x
    ctype <- content_type %||% "application/octet-stream"
  } else {
    stop("`x` must be a `raw` vector, `terrio_rast`, or `terrio_vect`.", call. = FALSE)
  }

  total <- length(payload)
  etag <- tr_etag_validator_impl(payload)

  cors_headers <- list(
    "Access-Control-Allow-Origin" = "*",
    "Access-Control-Allow-Methods" = "GET, HEAD, OPTIONS",
    "Access-Control-Allow-Headers" = "Range, If-None-Match, If-Range",
    "Access-Control-Expose-Headers" = "Content-Range, Content-Length, Accept-Ranges, ETag",
    "Accept-Ranges" = "bytes",
    "Vary" = "Range",
    "ETag" = etag
  )

  is_weak_tag <- function(tag) grepl("^W/", trimws(tag))
  strip_weak <- function(tag) sub("^W/", "", trimws(tag))

  function(req) {
    method <- toupper(as.character(req$REQUEST_METHOD %||% "GET")[1L])
    if (identical(method, "OPTIONS")) {
      return(list(status = 204L, headers = cors_headers, body = raw(0)))
    }
    if (!method %in% c("GET", "HEAD")) {
      return(list(status = 405L, headers = cors_headers, body = raw(0)))
    }

    inm <- req$HTTP_IF_NONE_MATCH
    if (is.character(inm) && length(inm) == 1L && nzchar(trimws(inm))) {
      inm_trim <- trimws(inm)
      if (identical(inm_trim, "*") || identical(strip_weak(inm_trim), strip_weak(etag))) {
        return(list(status = 304L, headers = cors_headers, body = raw(0)))
      }
    }

    base_hdrs <- c(cors_headers, list("Content-Type" = ctype))
    full_resp <- function() {
      hdrs <- c(base_hdrs, list("Content-Length" = as.character(total)))
      body <- if (identical(method, "HEAD")) raw(0) else payload
      list(status = 200L, headers = hdrs, body = body)
    }

    # RFC 9110 §14.2: Range header applies only to GET requests
    if (identical(method, "HEAD")) {
      return(full_resp())
    }

    range_hdr <- req$HTTP_RANGE
    if_range <- req$HTTP_IF_RANGE
    if (is.character(if_range) && length(if_range) == 1L && nzchar(trimws(if_range))) {
      ifr <- trimws(if_range)
      # RFC 9110 §13.1.5: If-Range requires a strong validator match (weak validators never match)
      if (is_weak_tag(etag) || is_weak_tag(ifr) || !identical(ifr, etag)) {
        range_hdr <- NULL
      }
    }

    if (is.null(range_hdr) || !is.character(range_hdr) || !nzchar(trimws(range_hdr))) {
      return(full_resp())
    }

    rh <- trimws(range_hdr[1L])
    # RFC 9110 §14.2: Ignore unrecognized range units and return full 200 representation
    if (!grepl("^bytes=", rh, ignore.case = TRUE)) {
      return(full_resp())
    }
    spec <- trimws(sub("^bytes=", "", rh, ignore.case = TRUE))
    # Multi-range fallback to 200 OK full payload (never multipart/byteranges)
    if (grepl(",", spec, fixed = TRUE)) {
      return(full_resp())
    }

    if (total == 0L) {
      hdrs <- c(base_hdrs, list("Content-Range" = "bytes */0"))
      return(list(status = 416L, headers = hdrs, body = raw(0)))
    }

    start_0 <- NA_real_
    end_0 <- NA_real_
    if (grepl("^-[0-9]+$", spec)) {
      suffix_len <- as.double(substring(spec, 2L))
      if (!is.finite(suffix_len) || suffix_len <= 0) {
        hdrs <- c(base_hdrs, list("Content-Range" = sprintf("bytes */%d", total)))
        return(list(status = 416L, headers = hdrs, body = raw(0)))
      }
      n_take <- min(suffix_len, as.double(total))
      start_0 <- as.double(total) - n_take
      end_0 <- as.double(total) - 1.0
    } else if (grepl("^[0-9]+-$", spec)) {
      start_0 <- as.double(sub("-$", "", spec))
      end_0 <- as.double(total) - 1.0
    } else if (grepl("^[0-9]+-[0-9]+$", spec)) {
      parts <- as.double(strsplit(spec, "-", fixed = TRUE)[[1L]])
      start_0 <- parts[1L]
      end_0 <- min(parts[2L], as.double(total) - 1.0)
    }

    if (!is.finite(start_0) || !is.finite(end_0) || start_0 < 0 || start_0 >= total || end_0 < start_0) {
      hdrs <- c(base_hdrs, list("Content-Range" = sprintf("bytes */%d", total)))
      return(list(status = 416L, headers = hdrs, body = raw(0)))
    }

    s1 <- as.integer(start_0) + 1L
    s2 <- as.integer(end_0) + 1L
    chunk_len <- s2 - s1 + 1L
    hdrs <- c(
      base_hdrs,
      list(
        "Content-Range" = sprintf("bytes %.0f-%.0f/%d", start_0, end_0, total),
        "Content-Length" = as.character(chunk_len)
      )
    )
    body <- if (identical(method, "HEAD")) raw(0) else payload[s1:s2]
    list(status = 206L, headers = hdrs, body = body)
  }
}
