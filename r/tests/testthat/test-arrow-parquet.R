# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

test_that("pure-Rust GeoParquet round-trips geometries, attributes, CRS, and bbox filters", {
  drvs <- tr_drivers()
  expect_true("Parquet" %in% drvs$name[drvs$kind == "vector"])

  v <- tr_vector(
    c("POINT (-99.13 19.43)", "POINT (-98.20 19.04)", "POINT (10.0 50.0)"),
    attrs = data.frame(
      id = 1:3,
      score = c(1.5, 2.5, 3.5),
      active = c(TRUE, FALSE, TRUE),
      city = c("CDMX", "Puebla", "Frankfurt"),
      when = as.Date(c("2026-01-01", "2026-01-02", "2026-01-03")),
      stringsAsFactors = FALSE
    ),
    crs = "EPSG:4326",
    layer = "cities"
  )

  tf <- tempfile(fileext = ".parquet")
  on.exit(unlink(tf), add = TRUE)
  tr_write(v, tf)
  expect_true(file.exists(tf))

  v_back <- tr_vector(tf)
  expect_identical(tr_crs(v_back)$epsg, 4326L)
  expect_identical(dim(v_back), c(3L, 5L))
  df <- as.data.frame(v_back)
  expect_identical(df$city, c("CDMX", "Puebla", "Frankfurt"))
  expect_identical(df$active, c(TRUE, FALSE, TRUE))
  expect_s3_class(df$when, "Date")

  v_sub <- tr_vector(tf, ext = c(xmin = -100, ymin = 18, xmax = -97, ymax = 20))
  expect_identical(as.data.frame(v_sub)$city, c("CDMX", "Puebla"))
})

test_that("tr_to_arrow() and tr_from_arrow() round-trip Arrow IPC streams in wkb and geoarrow", {
  v <- tr_vector(
    c("POINT (1 2)", "POINT (3 4)"),
    attrs = data.frame(id = 10:11, name = c("a", "b")),
    crs = "EPSG:4326"
  )

  ipc_wkb <- tr_to_arrow(v, geometry_encoding = "wkb", fid_column = "fid", format = "ipc")
  expect_true(is.raw(ipc_wkb))
  v_wkb <- tr_from_arrow(ipc_wkb, layer = "pts")
  expect_identical(tr_list_layers(v_wkb), "pts")
  expect_identical(tr_crs(v_wkb)$epsg, 4326L)
  expect_identical(as.data.frame(v_wkb, geometry = "wkt")$geometry, c("POINT (1 2)", "POINT (3 4)"))

  ipc_sep <- tr_to_arrow(v, geometry_encoding = "geoarrow", coordinates = "separated", format = "ipc")
  v_sep <- tr_from_arrow(ipc_sep)
  expect_identical(as.data.frame(v_sep, geometry = "wkt")$geometry, c("POINT (1 2)", "POINT (3 4)"))

  ipc_int <- tr_to_arrow(v, geometry_encoding = "geoarrow", coordinates = "interleaved", format = "ipc")
  v_int <- tr_from_arrow(ipc_int)
  expect_identical(as.data.frame(v_int, geometry = "wkt")$geometry, c("POINT (1 2)", "POINT (3 4)"))
})

test_that("nanoarrow C Data Stream bridge preserves GeoArrow extension metadata and CRS", {
  skip_if_not_installed("nanoarrow")

  v <- tr_vector(
    c("POINT (-99 19)", "POINT (-98 20)"),
    attrs = data.frame(id = 1:2, label = c("x", "y")),
    crs = "EPSG:4326"
  )

  s <- tr_to_arrow(v, format = "stream")
  expect_s3_class(s, "nanoarrow_array_stream")
  sch <- nanoarrow::infer_nanoarrow_schema(v)
  geom_child <- sch$children$geometry
  expect_identical(geom_child$metadata[["ARROW:extension:name"]], "geoarrow.wkb")
  expect_true(grepl("4326", geom_child$metadata[["ARROW:extension:metadata"]]))

  v_back <- tr_from_arrow(s, crs = "EPSG:3857")
  expect_identical(tr_crs(v_back)$epsg, 3857L)
  expect_identical(as.data.frame(v_back)$label, c("x", "y"))

  s2 <- nanoarrow::as_nanoarrow_array_stream(v)
  v_as <- as_terrio(s2)
  expect_identical(tr_crs(v_as)$epsg, 4326L)
  expect_identical(dim(v_as), c(2L, 2L))

  expect_error(tr_from_arrow(s), "released|invalid")

  v_vec_stream <- tr_vector(nanoarrow::as_nanoarrow_array_stream(v), layer = "stream_lyr", crs = "EPSG:3857")
  expect_identical(tr_list_layers(v_vec_stream), "stream_lyr")
  expect_identical(tr_crs(v_vec_stream)$epsg, 3857L)

  s_geo <- nanoarrow::as_nanoarrow_array_stream(v, geometry_encoding = "geoarrow")
  on.exit(try(s_geo$release(), silent = TRUE), add = TRUE)
  expect_identical(s_geo$get_schema()$children$geometry$metadata[["ARROW:extension:name"]], "geoarrow.point")

  s_sch <- nanoarrow::as_nanoarrow_array_stream(v, schema = sch)
  on.exit(try(s_sch$release(), silent = TRUE), add = TRUE)
  expect_true(nanoarrow::nanoarrow_pointer_is_valid(s_sch))

  expect_error(tr_to_arrow(v, geometry_column = NA_character_), "character")
  expect_error(tr_to_arrow(v, geometry_column = "g", fid_column = "g"), "distinct")
  expect_error(tr_from_arrow(tr_to_arrow(v, format = "ipc"), crs = NA_character_), "character")
})
