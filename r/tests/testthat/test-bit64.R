# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

test_that("bit64::integer64 vector attributes round-trip losslessly across formats, Arrow, sf, and zonal", {
  skip_if_not_installed("bit64")

  vals_str <- c(
    "-9223372036854775807",
    "-9007199254740993",
    "9007199254740993",
    "9218868437227407266",
    "9223372036854775807",
    NA
  )
  vals_64 <- bit64::as.integer64(vals_str)
  wkt <- c(
    "POLYGON ((0 0, 1 0, 1 1, 0 1, 0 0))",
    "POLYGON ((1 0, 2 0, 2 1, 1 1, 1 0))",
    "POLYGON ((2 0, 3 0, 3 1, 2 1, 2 0))",
    "POLYGON ((3 0, 4 0, 4 1, 3 1, 3 0))",
    "POLYGON ((4 0, 5 0, 5 1, 4 1, 4 0))",
    "POLYGON ((5 0, 6 0, 6 1, 5 1, 5 0))"
  )

  v <- tr_vector(wkt, attrs = data.frame(ord = seq_along(vals_str), id64 = vals_64), crs = "EPSG:4326")
  df <- as.data.frame(v)
  expect_s3_class(df$id64, "integer64")
  expect_identical(as.character(df$id64), vals_str)
  expect_identical(is.na(df$id64), is.na(vals_64))

  # Point data.frame with integer64 attribute column and integer64 coordinate column
  pt_df <- data.frame(
    x = bit64::as.integer64(c("10", "20")),
    y = c(30.5, 40.5),
    id64 = bit64::as.integer64(c("9007199254740993", "9223372036854775807"))
  )
  vp <- tr_vector(pt_df, crs = "EPSG:4326")
  vp_df <- as.data.frame(vp)
  expect_s3_class(vp_df$id64, "integer64")
  expect_identical(as.character(vp_df$id64), c("9007199254740993", "9223372036854775807"))

  # Disk round-trips across lossless binary formats: GPKG, FlatGeobuf, Parquet
  tmp_files <- character()
  on.exit(unlink(tmp_files), add = TRUE)
  for (ext in c(".gpkg", ".fgb", ".parquet")) {
    tf <- tempfile(fileext = ext)
    tmp_files <- c(tmp_files, tf)
    tr_write(v, tf)
    v_back <- tr_vector(tf)
    df_back <- as.data.frame(v_back)
    # FlatGeobuf spatially orders features when writing its R-tree index.
    df_back <- df_back[order(df_back$ord), ]
    expect_s3_class(df_back$id64, "integer64")
    expect_identical(as.character(df_back$id64), vals_str)
  }

  # Arrow IPC round-trip (and stream if nanoarrow is installed)
  ipc <- tr_to_arrow(v, format = "ipc")
  v_ipc <- tr_from_arrow(ipc)
  df_ipc <- as.data.frame(v_ipc)
  expect_s3_class(df_ipc$id64, "integer64")
  expect_identical(as.character(df_ipc$id64), vals_str)
  if (requireNamespace("nanoarrow", quietly = TRUE)) {
    st <- tr_to_arrow(v, format = "stream")
    v_st <- tr_from_arrow(st)
    expect_identical(as.character(as.data.frame(v_st)$id64), vals_str)
  }

  # sf round-trip
  if (requireNamespace("sf", quietly = TRUE)) {
    s <- as_sf(v)
    expect_s3_class(s$id64, "integer64")
    expect_identical(as.character(s$id64), vals_str)
    v_sf <- as_terrio(s)
    expect_identical(as.character(as.data.frame(v_sf)$id64), vals_str)
  }

  # Zonal statistics bind = TRUE preserves zone integer64 attributes
  r <- tr_raster(
    matrix(seq_len(6L), nrow = 1L, ncol = 6L),
    ext = c(xmin = 0, ymin = 0, xmax = 6, ymax = 1),
    crs = "EPSG:4326"
  )
  zs <- as.data.frame(tr_zonal_stats(v, r, stats = "mean"))
  expect_s3_class(zs$id64, "integer64")
  expect_identical(as.character(zs$id64), vals_str)

  # Exact <= 2^53 integer64 columns stay Integer schema fields (not Float)
  if (requireNamespace("jsonlite", quietly = TRUE)) {
    v_small64 <- tr_vector(
      c("POINT (0 0)", "POINT (1 1)"),
      attrs = data.frame(small = bit64::as.integer64(c("10", "5000000000"))),
      crs = "EPSG:4326"
    )
    inf <- tr_info(v_small64)
    expect_identical(inf$layers$fields[[1L]]$field_type[1L], "Integer")
    expect_equal(as.data.frame(v_small64)$small, c(10, 5000000000))
  }
})

test_that("64-bit integers fall back losslessly to character when disabled or containing i64::MIN", {
  skip_if_not_installed("bit64")

  tf_i64 <- tempfile(fileext = ".geojson")
  on.exit(unlink(tf_i64), add = TRUE)
  writeLines(
    '{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"id":9007199254740993},"geometry":{"type":"Point","coordinates":[0,0]}}]}',
    tf_i64
  )
  v <- tr_vector(tf_i64)
  old_opt <- options(terrio.use_bit64 = FALSE)
  on.exit(options(old_opt), add = TRUE)
  expect_identical(as.data.frame(v)$id, "9007199254740993")

  v_poly <- tr_vector(
    "POLYGON ((0 0, 1 0, 1 1, 0 1, 0 0))",
    attrs = data.frame(id64 = bit64::as.integer64("9007199254740993")),
    crs = "EPSG:4326"
  )
  r <- tr_raster(
    matrix(1L, nrow = 1L, ncol = 1L),
    ext = c(xmin = 0, ymin = 0, xmax = 1, ymax = 1),
    crs = "EPSG:4326"
  )
  zs <- as.data.frame(tr_zonal_stats(v_poly, r, stats = "mean"))
  expect_identical(zs$id64, "9007199254740993")
  options(old_opt)

  # A column containing i64::MIN (-2^63) falls back to lossless character even
  # when bit64 is installed and enabled (TopoJSON preserves exact 64-bit ends,
  # whereas GeoJSON reads i64::MIN as a clamped real matching GDAL).
  tf_min <- tempfile(fileext = ".topojson")
  on.exit(unlink(tf_min), add = TRUE)
  writeLines(
    '{"type":"Topology","arcs":[[[0,0],[1,0],[1,1],[0,1],[0,0]]],"objects":{"zones":{"type":"GeometryCollection","geometries":[{"type":"Polygon","arcs":[[0]],"properties":{"big_id":9007199254740993}},{"type":"Polygon","arcs":[[0]],"properties":{"big_id":-9223372036854775808}}]}}}',
    tf_min
  )
  v_min <- tr_vector(tf_min)
  expect_identical(
    as.data.frame(v_min)$big_id,
    c("9007199254740993", "-9223372036854775808")
  )
  zs_min <- as.data.frame(tr_zonal_stats(v_min, r, stats = "mean"))
  expect_identical(
    zs_min$big_id,
    c("9007199254740993", "-9223372036854775808")
  )

  # Invalid integer64 storage mode fails explicitly
  bad <- structure(1:2, class = "integer64")
  expect_error(
    tr_vector(c("POINT (0 0)", "POINT (1 1)"), attrs = data.frame(bad = I(bad)), crs = "EPSG:4326"),
    "storage mode"
  )
})
