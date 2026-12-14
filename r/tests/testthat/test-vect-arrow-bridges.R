# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

test_that("vector formats (FlatGeobuf, GeoPackage, GeoJSON, Shapefile) round-trip cleanly", {
  pts_df <- data.frame(
    lon = c(-99.13, -103.35, -100.31),
    lat = c(19.43, 20.67, 25.68),
    city = c("CDMX", "GDL", "MTY"),
    pop_m = c(9.2, 1.5, 1.1),
    capital = c(TRUE, FALSE, FALSE),
    rank = 1:3,
    stringsAsFactors = FALSE
  )
  v <- tr_vect(pts_df, crs = "EPSG:4326")
  expect_s3_class(v, "terrio_vect")
  expect_identical(dim(v), c(3L, 4L))
  expect_identical(tr_crs(v)$epsg, 4326L)

  for (ext in c(".fgb", ".gpkg", ".geojson", ".shp")) {
    tf <- tempfile(fileext = ext)
    tr_write(v, tf)
    v2 <- tr_vect(tf)
    expect_identical(dim(v2)[1L], 3L)
    df2 <- as.data.frame(v2)
    df2 <- df2[order(df2$rank), , drop = FALSE]
    expect_equal(df2$pop_m, pts_df$pop_m, tolerance = 1e-6)
    unlink(Sys.glob(paste0(tools::file_path_sans_ext(tf), ".*")))
  }

  # Remote SparseFile FlatGeobuf streaming with spatial bbox filter
  fgb_raw <- tr_write_bytes(v, "cities.fgb", driver = "FlatGeobuf")
  v_sub <- tr_vect(
    "https://example.invalid/cities.fgb",
    bbox = c(-100, 19, -98, 20),
    fetch_fn = function(off, len) {
      s1 <- as.integer(off) + 1L
      s2 <- min(length(fgb_raw), as.integer(off + len))
      fgb_raw[s1:s2]
    },
    file_size = length(fgb_raw)
  )
  expect_identical(dim(v_sub)[1L], 1L)
  expect_identical(as.data.frame(v_sub)$city, "CDMX")
})

test_that("zero-crate 60-line Arrow C Data Interface exports valid GeoArrow WKB stream", {
  skip_if_not_installed("nanoarrow")

  df <- data.frame(
    x = c(-99.13, -100.31),
    y = c(19.43, 25.68),
    id = c(10L, NA_integer_),
    score = c(3.5, NA_real_),
    flag = c(TRUE, FALSE),
    label = c("alpha", NA_character_),
    stringsAsFactors = FALSE
  )
  v <- tr_vect(df, crs = "EPSG:4326")

  stream <- nanoarrow::as_nanoarrow_array_stream(v)
  schema <- nanoarrow::infer_nanoarrow_schema(stream)
  parsed_schema <- nanoarrow::nanoarrow_schema_parse(schema)
  expect_identical(parsed_schema$type, "struct")

  geom_child <- schema$children$geometry
  geom_parsed <- nanoarrow::nanoarrow_schema_parse(geom_child)
  expect_identical(geom_parsed$extension_name, "geoarrow.wkb")
  expect_match(rawToChar(geom_parsed$extension_metadata), "4326")

  out_df <- as.data.frame(tr_arrow_stream(v))
  expect_identical(nrow(out_df), 2L)
  expect_identical(out_df$id, c(10L, NA_integer_))
  expect_equal(out_df$score, c(3.5, NA_real_))
  expect_identical(out_df$flag, c(TRUE, FALSE))
  expect_identical(out_df$label, c("alpha", NA_character_))
  expect_identical(length(out_df$geometry[[1L]]), 21L)
})

test_that("terra, sf, and wk bridges round-trip without data loss", {
  if (requireNamespace("wk", quietly = TRUE)) {
    v <- tr_vect("LINESTRING (-100 19, -99 20)", crs = "EPSG:4326")
    w <- wk::as_wkb(v)
    expect_s3_class(w, "wk_wkb")
    v_back <- as_terrio(w)
    expect_identical(dim(v_back)[1L], 1L)
  }

  if (requireNamespace("terra", quietly = TRUE)) {
    m <- matrix(as.double(1:16), 4, 4, byrow = TRUE)
    r <- tr_rast(m, ext = c(-100, -96, 18, 22), crs = "EPSG:4326", names = "band_a")
    sr <- as_terra(r)
    expect_s4_class(sr, "SpatRaster")
    r2 <- as_terrio(sr)
    expect_equal(as.matrix(r2, wide = TRUE), m)

    vp <- tr_vect(data.frame(x = c(-99, -98), y = c(19, 20), val = c(1.5, 2.5)), crs = "EPSG:4326")
    sv <- as_terra(vp)
    expect_s4_class(sv, "SpatVector")
    vp2 <- as_terrio(sv)
    expect_equal(as.data.frame(vp2)$val, c(1.5, 2.5))
  }

  if (requireNamespace("sf", quietly = TRUE)) {
    vp <- tr_vect(data.frame(x = c(-99, -98), y = c(19, 20), name = c("a", "b")), crs = "EPSG:4326")
    sfo <- as_sf(vp)
    expect_s3_class(sfo, "sf")
    vp_back <- as_terrio(sfo)
    expect_identical(as.data.frame(vp_back)$name, c("a", "b"))
  }
})
