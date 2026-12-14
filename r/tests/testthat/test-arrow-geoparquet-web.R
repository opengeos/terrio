# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

test_that("chunked Arrow C Data Stream round-trips mixed attributes, CRS, and null geometries", {
  df <- data.frame(
    id = c(1L, 2L, NA_integer_, 4L, 5L),
    big = c(5000000000, -5000000000, 42, NA_real_, 0),
    score = c(1.25, NA_real_, -3.5, 0.0, 99.75),
    flag = c(TRUE, FALSE, NA, TRUE, FALSE),
    label = c("alpha", "México", NA_character_, "", "omega"),
    stringsAsFactors = FALSE
  )
  wkts <- c(
    "POINT (-99.1332 19.4326)",
    "POINT (-98.2063 19.0414)",
    NA_character_,
    "POINT (-100.3161 25.6866)",
    "POINT (-103.3496 20.6597)"
  )
  v <- tr_vect(wkts, attrs = df, crs = "EPSG:4326")

  # Multi-batch round-trip (batch_size = 2 -> 3 batches: 2 + 2 + 1)
  s <- tr_arrow_stream(v, batch_size = 2L)
  v2 <- tr_from_arrow(s)

  expect_s3_class(v2, "terrio_vect")
  expect_equal(nrow(v2), 5L)
  expect_equal(ncol(v2), 5L)
  expect_false(tr_crs(v2)$is_empty)
  expect_true(nzchar(tr_crs(v2)$wkt))

  out_df <- as.data.frame(v2)
  expect_equal(out_df$id, df$id)
  expect_equal(as.numeric(out_df$big), df$big)
  expect_equal(out_df$score, df$score)
  expect_equal(out_df$flag, df$flag)
  expect_equal(out_df$label, df$label)

  out_wkt <- tr_wkt(v2)
  expect_true(is.na(out_wkt[3L]))
  expect_match(out_wkt[1L], "^POINT")
})

test_that("self-owned terrio_arrow_stream pointer moves cleanly and rejects double consumption", {
  v <- tr_vect(c("POINT (1 2)", "POINT (3 4)"), attrs = data.frame(k = 10:11), crs = "EPSG:4326")
  raw_stream <- terrio:::tr_alloc_arrow_stream_impl()
  expect_s3_class(raw_stream, "terrio_arrow_stream")

  terrio:::tr_vect_export_arrow_stream_impl(terrio:::.vect_handle(v), raw_stream, 1L, FALSE, "")
  v_back <- as_terrio(raw_stream)
  expect_equal(nrow(v_back), 2L)
  expect_equal(as.data.frame(v_back)$k, 10:11)

  # Second consumption must fail safely without segfaulting
  expect_error(tr_from_arrow(raw_stream), "already been consumed")
})

test_that("nanoarrow delayed S3 methods, geoarrow.wkt, geoarrow.point, dict, offsets, and Overture policy work", {
  skip_if_not_installed("nanoarrow")

  v <- tr_vect(
    c("POINT (175 -18)", "POINT (-175 18)", "POINT (0 0)"),
    attrs = data.frame(name = c("fiji_w", "fiji_e", "null_island"), stringsAsFactors = FALSE),
    crs = "EPSG:4326"
  )

  # Delayed S3 methods registered on load
  sc <- nanoarrow::infer_nanoarrow_schema(v)
  expect_equal(sc$children$geometry$metadata[["ARROW:extension:name"]], "geoarrow.wkb")
  ext_meta <- jsonlite::fromJSON(sc$children$geometry$metadata[["ARROW:extension:metadata"]], simplifyVector = FALSE)
  expect_true(is.list(ext_meta$crs))

  # Antimeridian-crossing bbox filter (xmin = 170 > xmax = -170)
  v_anti <- tr_from_arrow(nanoarrow::as_nanoarrow_array_stream(v), bbox = c(170, -25, -170, 25))
  expect_equal(nrow(v_anti), 2L)
  expect_equal(as.data.frame(v_anti)$name, c("fiji_w", "fiji_e"))

  # geoarrow.wkt + factor (dictionary-encoded string)
  wkt_storage_schema <- nanoarrow::na_struct(list(
    cat = nanoarrow::na_dictionary(nanoarrow::na_string(), nanoarrow::na_int32()),
    geom = nanoarrow::na_string()
  ))
  wkt_schema <- nanoarrow::na_struct(list(
    cat = nanoarrow::na_dictionary(nanoarrow::na_string(), nanoarrow::na_int32()),
    geom = nanoarrow::na_extension(nanoarrow::na_string(), "geoarrow.wkt", "{\"crs\":\"EPSG:4326\"}")
  ))
  b1 <- nanoarrow::as_nanoarrow_array(
    data.frame(
      cat = factor(c("road", "river", "road")),
      geom = c("LINESTRING (0 0, 1 1)", "LINESTRING (2 2, 3 3)", "LINESTRING (4 4, 5 5)"),
      stringsAsFactors = FALSE
    ),
    schema = wkt_storage_schema
  )
  # Slice batch with non-zero offset = 1, length = 2, preceded by a 0-row batch
  b0 <- nanoarrow::nanoarrow_array_modify(b1, list(offset = 0L, length = 0L), validate = FALSE)
  b1_sliced <- nanoarrow::nanoarrow_array_modify(b1, list(offset = 1L, length = 2L), validate = FALSE)
  nanoarrow::nanoarrow_array_set_schema(b0, wkt_schema, validate = FALSE)
  nanoarrow::nanoarrow_array_set_schema(b1_sliced, wkt_schema, validate = FALSE)
  st_sliced <- nanoarrow::basic_array_stream(list(b0, b1_sliced), schema = wkt_schema, validate = FALSE)
  v_sliced <- tr_from_arrow(st_sliced)
  expect_equal(nrow(v_sliced), 2L)
  expect_equal(as.data.frame(v_sliced)$cat, c("river", "road"))
  expect_match(tr_crs(v_sliced)$wkt, "4326|WGS 84")

  # geoarrow.point (+s struct {x, y})
  pt_storage_schema <- nanoarrow::na_struct(list(
    id = nanoarrow::na_int32(),
    geometry = nanoarrow::na_struct(list(x = nanoarrow::na_double(), y = nanoarrow::na_double()))
  ))
  pt_struct_schema <- nanoarrow::na_struct(list(
    id = nanoarrow::na_int32(),
    geometry = nanoarrow::na_extension(
      nanoarrow::na_struct(list(x = nanoarrow::na_double(), y = nanoarrow::na_double())),
      "geoarrow.point",
      "{\"crs\":\"OGC:CRS84\"}"
    )
  ))
  pt_arr <- nanoarrow::as_nanoarrow_array(
    data.frame(id = 1:2, geometry = I(data.frame(x = c(-99.1, -98.2), y = c(19.4, 19.0)))),
    schema = pt_storage_schema
  )
  nanoarrow::nanoarrow_array_set_schema(pt_arr, pt_struct_schema, validate = FALSE)
  v_pts <- tr_from_arrow(nanoarrow::basic_array_stream(list(pt_arr), schema = pt_struct_schema, validate = FALSE))
  expect_equal(nrow(v_pts), 2L)
  expect_equal(as.numeric(tr_ext(v_pts)), c(-99.1, -98.2, 19.0, 19.4), tolerance = 1e-6)

  # geoarrow.point (+w:2 fixed_size_list<double>[2])
  fsl_geom_schema <- nanoarrow::na_extension(
    nanoarrow::na_fixed_size_list(nanoarrow::na_double(), 2L),
    "geoarrow.point"
  )
  coords_child <- nanoarrow::as_nanoarrow_array(c(10.5, 20.5, 30.5, 40.5), schema = nanoarrow::na_double())
  fsl_geom_arr <- nanoarrow::nanoarrow_array_init(fsl_geom_schema)
  fsl_geom_arr <- nanoarrow::nanoarrow_array_modify(
    fsl_geom_arr,
    list(length = 2L, null_count = 0L, buffers = list(NULL), children = list(coords_child))
  )
  fsl_batch_schema <- nanoarrow::na_struct(list(id = nanoarrow::na_int32(), geometry = fsl_geom_schema))
  fsl_batch <- nanoarrow::nanoarrow_array_init(fsl_batch_schema)
  fsl_batch <- nanoarrow::nanoarrow_array_modify(
    fsl_batch,
    list(
      length = 2L,
      null_count = 0L,
      buffers = list(NULL),
      children = list(nanoarrow::as_nanoarrow_array(7:8), fsl_geom_arr)
    )
  )
  v_fsl <- tr_from_arrow(nanoarrow::basic_array_stream(list(fsl_batch), validate = FALSE))
  expect_equal(nrow(v_fsl), 2L)
  expect_equal(as.numeric(tr_ext(v_fsl)), c(10.5, 30.5, 20.5, 40.5), tolerance = 1e-6)

  # Overture Maps nested column simulation (`names` struct column)
  nested_df <- data.frame(
    id = 1:2,
    names = I(data.frame(primary = c("A", "B"), stringsAsFactors = FALSE)),
    geom = c("POINT (0 0)", "POINT (1 1)"),
    stringsAsFactors = FALSE
  )
  nested_storage_schema <- nanoarrow::na_struct(list(
    id = nanoarrow::na_int32(),
    names = nanoarrow::na_struct(list(primary = nanoarrow::na_string())),
    geom = nanoarrow::na_string()
  ))
  nested_schema <- nanoarrow::na_struct(list(
    id = nanoarrow::na_int32(),
    names = nanoarrow::na_struct(list(primary = nanoarrow::na_string())),
    geom = nanoarrow::na_extension(nanoarrow::na_string(), "geoarrow.wkt")
  ))
  nested_arr <- nanoarrow::as_nanoarrow_array(nested_df, schema = nested_storage_schema)
  nanoarrow::nanoarrow_array_set_schema(nested_arr, nested_schema, validate = FALSE)

  expect_warning(
    v_overture <- tr_from_arrow(
      nanoarrow::basic_array_stream(list(nested_arr), schema = nested_schema, validate = FALSE),
      unsupported = "warn"
    ),
    class = "terrio_unsupported_columns"
  )
  expect_equal(names(v_overture), "id")
  expect_equal(nrow(v_overture), 2L)

  nested_arr2 <- nanoarrow::as_nanoarrow_array(nested_df, schema = nested_storage_schema)
  nanoarrow::nanoarrow_array_set_schema(nested_arr2, nested_schema, validate = FALSE)
  expect_error(
    tr_from_arrow(
      nanoarrow::basic_array_stream(list(nested_arr2), schema = nested_schema, validate = FALSE),
      unsupported = "error"
    ),
    "Unsupported Arrow column"
  )
})

test_that("GeoParquet v1.1 metadata builder, covering bbox, and CRS null/omitted semantics comply with spec", {
  v <- tr_vect(
    c("POINT (-99.1 19.4)", NA_character_),
    attrs = data.frame(bbox = c("user_attr_1", "user_attr_2"), stringsAsFactors = FALSE),
    crs = "EPSG:4326"
  )
  vh <- terrio:::.vect_handle(v)
  geom_col <- terrio:::tr_vect_choose_geom_col_impl(vh)
  expect_equal(geom_col, "geometry")

  # Collision-free covering bbox column naming when `bbox` already exists
  bbox_col <- terrio:::.choose_covering_bbox_col(names(v), geom_col)
  expect_equal(bbox_col, "geometry_bbox")

  geo_raw <- terrio:::tr_geoparquet_meta_build_impl(vh, geom_col, bbox_col)
  geo_obj <- jsonlite::fromJSON(geo_raw, simplifyVector = FALSE)
  expect_equal(geo_obj$version, "1.1.0")
  expect_equal(geo_obj$primary_column, "geometry")
  expect_equal(geo_obj$columns$geometry$encoding, "WKB")
  expect_true(is.list(geo_obj$columns$geometry$crs))
  expect_equal(geo_obj$columns$geometry$covering$bbox$xmin, list("geometry_bbox", "xmin"))

  # Verify null-geometry covering bbox row has parent struct null validity AND finite 0.0 (non-NaN) child floats
  if (requireNamespace("nanoarrow", quietly = TRUE)) {
    old_opt <- options(nanoarrow.warn_unregistered_extension = FALSE)
    on.exit(options(old_opt), add = TRUE)
    st <- nanoarrow::nanoarrow_allocate_array_stream()
    terrio:::tr_vect_export_arrow_stream_impl(vh, st, 10L, TRUE, bbox_col)
    batch <- st$get_next()
    st$release()

    bbox_arr <- batch$children[[bbox_col]]
    expect_equal(bbox_arr$null_count, 1L)
    # Validity bitmap bit 0 == 1 (valid), bit 1 == 0 (null) -> first byte & 0x03 == 0x01
    val_bytes <- as.raw(bbox_arr$buffers[[1L]])
    expect_equal(as.integer(val_bytes[1L]) %% 4L, 1L)

    xmin_child <- nanoarrow::convert_array(bbox_arr$children$xmin, double())
    expect_true(all(!is.nan(xmin_child)))
    expect_equal(xmin_child[2L], 0.0)
  }

  # Parser: omitted `crs` -> OGC:CRS84; explicit `"crs": null` -> `__TERRIO_NULL_CRS__` -> empty CRS
  parsed_omitted <- terrio:::tr_geoparquet_meta_parse_impl(
    '{"version":"1.1.0","primary_column":"geom","columns":{"geom":{"encoding":"WKB","geometry_types":["Point"]}}}'
  )
  expect_equal(parsed_omitted$primary_column, "geom")
  expect_equal(parsed_omitted$crs_override, "OGC:CRS84")

  parsed_null <- terrio:::tr_geoparquet_meta_parse_impl(
    '{"version":"1.1.0","primary_column":"geom","columns":{"geom":{"encoding":"WKB","crs":null,"geometry_types":["Point"]}}}'
  )
  expect_equal(parsed_null$crs_override, "__TERRIO_NULL_CRS__")

  s_null <- tr_arrow_stream(v)
  v_eng <- tr_from_arrow(s_null, crs = parsed_null$crs_override)
  expect_true(tr_crs(v_eng)$is_empty)
  expect_equal(tr_crs(v_eng)$wkt, "")
})

test_that("GeoParquet file I/O and tr_arrow_fetcher work end-to-end when arrow is installed", {
  if (!requireNamespace("arrow", quietly = TRUE)) {
    v <- tr_vect("POINT (0 0)", crs = "EPSG:4326")
    expect_error(tr_write(v, tempfile(fileext = ".parquet")), "requires package 'arrow'")
    expect_error(tr_vect(tempfile(fileext = ".parquet")), "requires package 'arrow'")
    return(invisible(NULL))
  }
  skip_if_not(isTRUE(arrow::arrow_with_parquet()))

  v <- tr_vect(
    c("POINT (-99.13 19.43)", "POINT (-98.20 19.04)", "POINT (2.35 48.85)"),
    attrs = data.frame(city = c("CDMX", "Puebla", "Paris"), pop = c(9.2, 1.7, 2.1), stringsAsFactors = FALSE),
    crs = "EPSG:4326"
  )
  tf_pq <- tempfile(fileext = ".parquet")
  on.exit(unlink(tf_pq), add = TRUE)

  tr_write(v, tf_pq)
  expect_true(file.exists(tf_pq))

  v_all <- tr_vect(tf_pq)
  expect_equal(nrow(v_all), 3L)
  expect_equal(names(v_all), c("city", "pop"))

  v_mx <- tr_vect(tf_pq, bbox = c(-100, 18, -97, 20), col_select = "city")
  expect_equal(nrow(v_mx), 2L)
  expect_equal(names(v_mx), "city")

  # tr_arrow_fetcher with LocalFileSystem over a COG
  r <- tr_rast(matrix(as.double(1:64), nrow = 8, ncol = 8), xmin = 0, xmax = 8, ymin = 0, ymax = 8, crs = "EPSG:4326")
  tf_cog <- tempfile(fileext = ".tif")
  on.exit(unlink(tf_cog), add = TRUE)
  tr_write(r, tf_cog, cog = TRUE)

  fs <- arrow::LocalFileSystem$create()
  src <- tr_arrow_fetcher(fs, tf_cog)
  r_remote <- tr_rast(src)
  expect_equal(dim(r_remote), c(8L, 8L, 1L))
  expect_equal(as.numeric(tr_values(r_remote)), as.numeric(tr_values(r)))
})

test_that("tr_data_uri and tr_range_handler implement RFC 4648, RFC 9110 Range, CORS, and ETag contracts", {
  # RFC 4648 Section 10 canonical Base64 test vectors
  expect_equal(terrio:::tr_base64_encode_impl(raw(0)), "")
  expect_equal(terrio:::tr_base64_encode_impl(charToRaw("f")), "Zg==")
  expect_equal(terrio:::tr_base64_encode_impl(charToRaw("fo")), "Zm8=")
  expect_equal(terrio:::tr_base64_encode_impl(charToRaw("foo")), "Zm9v")
  expect_equal(terrio:::tr_base64_encode_impl(charToRaw("foob")), "Zm9vYg==")
  expect_equal(terrio:::tr_base64_encode_impl(charToRaw("fooba")), "Zm9vYmE=")
  expect_equal(terrio:::tr_base64_encode_impl(charToRaw("foobar")), "Zm9vYmFy")

  v <- tr_vect("POINT (-99.13 19.43)", attrs = data.frame(id = 1L), crs = "EPSG:4326")
  uri_v <- tr_data_uri(v)
  expect_match(uri_v, "^data:application/geo\\+json;base64,")

  r <- tr_rast(matrix(as.double(1:16), 4, 4), crs = "EPSG:4326")
  uri_r <- tr_data_uri(r)
  expect_match(uri_r, "^data:image/png;base64,")

  expect_error(tr_data_uri(as.raw(1:32), max_bytes = 16), "exceeds `max_bytes`")

  # Security invariant: tr_range_handler rejects filesystem paths
  expect_error(tr_range_handler("/etc/passwd"), "never file paths")

  payload <- as.raw(0:99)
  h <- tr_range_handler(payload, content_type = "application/vnd.pmtiles")

  # OPTIONS preflight
  r_opt <- h(list(REQUEST_METHOD = "OPTIONS"))
  expect_equal(r_opt$status, 204L)
  expect_equal(r_opt$headers[["Access-Control-Allow-Origin"]], "*")
  expect_match(r_opt$headers[["Access-Control-Expose-Headers"]], "Content-Range")

  # Unsupported method -> 405
  expect_equal(h(list(REQUEST_METHOD = "POST"))$status, 405L)

  # Full GET -> 200
  r_200 <- h(list(REQUEST_METHOD = "GET"))
  expect_equal(r_200$status, 200L)
  expect_equal(r_200$body, payload)
  expect_equal(r_200$headers[["Accept-Ranges"]], "bytes")
  expect_equal(r_200$headers[["Vary"]], "Range")
  etag <- r_200$headers[["ETag"]]
  expect_true(nzchar(etag))

  # Conditional If-None-Match -> 304
  r_304 <- h(list(REQUEST_METHOD = "GET", HTTP_IF_NONE_MATCH = etag))
  expect_equal(r_304$status, 304L)
  expect_length(r_304$body, 0L)

  # Explicit range bytes=0-15 -> 206
  r_206 <- h(list(REQUEST_METHOD = "GET", HTTP_RANGE = "bytes=0-15"))
  expect_equal(r_206$status, 206L)
  expect_equal(r_206$headers[["Content-Range"]], "bytes 0-15/100")
  expect_equal(r_206$body, payload[1:16])

  # Open-ended range bytes=90- -> 206
  r_open <- h(list(REQUEST_METHOD = "GET", HTTP_RANGE = "bytes=90-"))
  expect_equal(r_open$status, 206L)
  expect_equal(r_open$headers[["Content-Range"]], "bytes 90-99/100")
  expect_equal(r_open$body, payload[91:100])

  # Suffix range bytes=-8 -> 206
  r_suf <- h(list(REQUEST_METHOD = "GET", HTTP_RANGE = "bytes=-8"))
  expect_equal(r_suf$status, 206L)
  expect_equal(r_suf$headers[["Content-Range"]], "bytes 92-99/100")
  expect_equal(r_suf$body, payload[93:100])

  # Clamped end bytes=95-500 -> 206
  r_clamp <- h(list(REQUEST_METHOD = "GET", HTTP_RANGE = "bytes=95-500"))
  expect_equal(r_clamp$status, 206L)
  expect_equal(r_clamp$headers[["Content-Range"]], "bytes 95-99/100")
  expect_equal(r_clamp$body, payload[96:100])

  # Out-of-bounds range -> 416 with bytes */100
  r_416 <- h(list(REQUEST_METHOD = "GET", HTTP_RANGE = "bytes=200-300"))
  expect_equal(r_416$status, 416L)
  expect_equal(r_416$headers[["Content-Range"]], "bytes */100")

  # Multi-range -> 200 full body fallback (never multipart/byteranges)
  r_multi <- h(list(REQUEST_METHOD = "GET", HTTP_RANGE = "bytes=0-3,10-15"))
  expect_equal(r_multi$status, 200L)
  expect_equal(r_multi$body, payload)

  # Unsupported range unit (RFC 9110 §14.2) -> ignored, returns 200 full representation
  r_unit <- h(list(REQUEST_METHOD = "GET", HTTP_RANGE = "items=0-1"))
  expect_equal(r_unit$status, 200L)
  expect_equal(r_unit$body, payload)

  # Full-content strong ETag: mutating a single interior byte changes the validator
  p_a <- as.raw(c(1, 2, 3, 4, 5))
  p_b <- as.raw(c(1, 2, 9, 4, 5))
  etag_a <- tr_range_handler(p_a)(list(REQUEST_METHOD = "HEAD"))$headers[["ETag"]]
  etag_b <- tr_range_handler(p_b)(list(REQUEST_METHOD = "HEAD"))$headers[["ETag"]]
  expect_false(identical(etag_a, etag_b))
  expect_false(startsWith(etag, "W/"))

  # HEAD ignores Range (RFC 9110 §14.2) -> 200 with empty body and full Content-Length
  r_head <- h(list(REQUEST_METHOD = "HEAD", HTTP_RANGE = "bytes=0-9"))
  expect_equal(r_head$status, 200L)
  expect_equal(r_head$headers[["Content-Length"]], "100")
  expect_length(r_head$body, 0L)

  # If-Range requires strong validator match (RFC 9110 §13.1.5): weak tag -> 200 full; strong match -> 206
  r_ifr_weak <- h(list(REQUEST_METHOD = "GET", HTTP_RANGE = "bytes=0-9", HTTP_IF_RANGE = paste0("W/", etag)))
  expect_equal(r_ifr_weak$status, 200L)
  expect_length(r_ifr_weak$body, 100L)

  r_ifr_miss <- h(list(REQUEST_METHOD = "GET", HTTP_RANGE = "bytes=0-9", HTTP_IF_RANGE = "\"stale\""))
  expect_equal(r_ifr_miss$status, 200L)
  expect_length(r_ifr_miss$body, 100L)

  r_ifr_hit <- h(list(REQUEST_METHOD = "GET", HTTP_RANGE = "bytes=0-9", HTTP_IF_RANGE = etag))
  expect_equal(r_ifr_hit$status, 206L)
  expect_length(r_ifr_hit$body, 10L)

  # End-to-end COG streaming directly through tr_range_handler()
  cog_handler <- tr_range_handler(r)
  cog_size <- as.double(cog_handler(list(REQUEST_METHOD = "HEAD"))$headers[["Content-Length"]])
  r_streamed <- tr_rast(
    "https://example.invalid/memory_cog.tif",
    fetch_fn = function(offset, length) {
      if (length <= 0 || offset >= cog_size) return(raw(0))
      end_byte <- min(offset + length - 1, cog_size - 1)
      rng <- sprintf("bytes=%.0f-%.0f", offset, end_byte)
      resp <- cog_handler(list(REQUEST_METHOD = "GET", HTTP_RANGE = rng))
      resp$body
    },
    file_size = cog_size
  )
  expect_equal(dim(r_streamed), dim(r))
  expect_equal(as.numeric(tr_values(r_streamed)), as.numeric(tr_values(r)))
})
