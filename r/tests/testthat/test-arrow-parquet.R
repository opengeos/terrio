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

  prj_tf <- tempfile(fileext = ".prj")
  on.exit(unlink(prj_tf), add = TRUE)
  writeLines(tr_crs("EPSG:3857")$wkt, prj_tf)
  expect_identical(tr_crs(tr_from_arrow(ipc_wkb, crs = prj_tf))$epsg, 3857L)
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

  bad_schema <- nanoarrow::na_struct(list(
    id = nanoarrow::na_double(),
    label = nanoarrow::na_string(),
    geometry = geom_child
  ))
  # nanoarrow cannot cast an existing nanoarrow_array_stream to another schema, and
  # we intentionally avoid a fallback that casts only when `arrow` is installed.
  expect_error(nanoarrow::as_nanoarrow_array_stream(v, schema = bad_schema))
  expect_error(nanoarrow::as_nanoarrow_array_stream(v, schema = nanoarrow::na_struct(list(wrong = nanoarrow::na_double()))))

  expect_error(tr_to_arrow(v, geometry_column = NA_character_), "character")
  expect_error(tr_to_arrow(v, geometry_column = "g", fid_column = "g"), "distinct")
  expect_error(tr_to_arrow(v, geometry_column = "id"), "collides")
  expect_error(tr_to_arrow(v, fid_column = "id"), "collides")
  expect_error(tr_from_arrow(tr_to_arrow(v, format = "ipc"), crs = NA_character_), "character")

  s_retry <- tr_to_arrow(v, format = "stream")
  expect_error(tr_from_arrow(s_retry, crs = "NOT_A_VALID_CRS"))
  expect_true(nanoarrow::nanoarrow_pointer_is_valid(s_retry))
  v_recovered <- tr_from_arrow(s_retry)
  expect_identical(dim(v_recovered), c(2L, 2L))

  s_active <- tr_to_arrow(v, format = "stream")
  expect_error(
    terrio:::tr_vect_to_arrow_stream_impl(terrio:::.env_field(v, "handle"), s_active, "wkb", "separated", "geometry", ""),
    "still active"
  )
  expect_identical(dim(tr_from_arrow(s_active)), c(2L, 2L))
  expect_false(nanoarrow::nanoarrow_pointer_is_valid(s_active))
  terrio:::tr_vect_to_arrow_stream_impl(terrio:::.env_field(v, "handle"), s_active, "wkb", "separated", "geometry", "")
  expect_true(nanoarrow::nanoarrow_pointer_is_valid(s_active))
  expect_identical(dim(tr_from_arrow(s_active)), c(2L, 2L))

  expect_error(nanoarrow::as_nanoarrow_array_stream(v, format = "ipc"), "only supports")
  expect_error(nanoarrow::infer_nanoarrow_schema(v, format = "ipc"), "only supports")
  s_fmt <- nanoarrow::as_nanoarrow_array_stream(v, format = "stream")
  on.exit(try(s_fmt$release(), silent = TRUE), add = TRUE)
  expect_true(nanoarrow::nanoarrow_pointer_is_valid(s_fmt))
  expect_identical(
    nanoarrow::infer_nanoarrow_schema(v, format = "stream")$children$geometry$metadata[["ARROW:extension:name"]],
    "geoarrow.wkb"
  )
})

test_that("Arrow and GeoParquet preserve +/-Inf floats, fid_column, empty/NA geometries, and parent Struct nulls", {
  v_inf <- tr_vector(
    c("POINT (1 2)", "POINT (3 4)", NA_character_),
    attrs = data.frame(val = c(Inf, -Inf, NA_real_)),
    crs = "EPSG:4326"
  )
  ipc_inf <- tr_to_arrow(v_inf, fid_column = "fid", format = "ipc")
  v_ipc_back <- tr_from_arrow(ipc_inf)
  df_ipc <- as.data.frame(v_ipc_back, geometry = "wkt")
  expect_identical(df_ipc$val, c(Inf, -Inf, NA_real_))
  expect_identical(df_ipc$fid, 1:3)
  expect_true(is.na(df_ipc$geometry[3L]))

  tf <- tempfile(fileext = ".parquet")
  on.exit(unlink(tf), add = TRUE)
  tr_write(v_inf, tf)
  v_pq <- tr_vector(tf)
  expect_identical(as.data.frame(v_pq)$val, c(Inf, -Inf, NA_real_))

  v_empty <- v_inf[integer(0)]
  v_empty_back <- tr_from_arrow(tr_to_arrow(v_empty, format = "ipc"))
  expect_identical(dim(v_empty_back), c(0L, 1L))

  skip_if_not_installed("nanoarrow")
  v_stream_back <- tr_from_arrow(tr_to_arrow(v_inf, format = "stream"))
  expect_identical(as.data.frame(v_stream_back)$val, c(Inf, -Inf, NA_real_))

  wkb_raw <- list(
    as.raw(c(1, 1, 0, 0, 0, rep(0, 16))),
    as.raw(c(1, 1, 0, 0, 0, rep(0, 16)))
  )
  meta_arr <- nanoarrow::as_nanoarrow_array(
    data.frame(a = c(7L, 9L)),
    schema = nanoarrow::na_struct(list(a = nanoarrow::na_int32()), nullable = TRUE)
  )
  meta_arr <- nanoarrow::nanoarrow_array_modify(meta_arr, list(null_count = 1L, buffers = list(as.raw(0x02))))
  geom_arr <- nanoarrow::as_nanoarrow_array(wkb_raw, schema = nanoarrow::na_binary())
  top_arr <- nanoarrow::nanoarrow_array_init(nanoarrow::na_struct(list(
    meta = nanoarrow::infer_nanoarrow_schema(meta_arr),
    geometry = nanoarrow::infer_nanoarrow_schema(geom_arr)
  )))
  top_arr <- nanoarrow::nanoarrow_array_modify(top_arr, list(length = 2L, children = list(meta = meta_arr, geometry = geom_arr)))
  st <- nanoarrow::basic_array_stream(list(top_arr))
  v_struct <- tr_from_arrow(st)
  vals <- as.data.frame(v_struct)[["meta.a"]]
  expect_true(is.na(vals[1L]))
  expect_equal(vals[2L], 9)

  mp_and_pt <- tr_vector(c("MULTIPOINT ((0 0), (1 1))", "POINT (2 3)"))
  mixed_geom_arr <- nanoarrow::collect_array_stream(tr_to_arrow(mp_and_pt, format = "stream"))[[1L]]$children$geometry
  mixed_geom_plain <- nanoarrow::nanoarrow_array_init(nanoarrow::na_binary(nullable = FALSE))
  mixed_geom_plain <- nanoarrow::nanoarrow_array_modify(mixed_geom_plain, list(
    length = 2L,
    null_count = 0L,
    buffers = mixed_geom_arr$buffers
  ))
  a_nonnull <- nanoarrow::as_nanoarrow_array(c(NA_integer_, 9L), schema = nanoarrow::na_int32(nullable = TRUE))
  b_nonnull <- nanoarrow::as_nanoarrow_array(c(5L, 9L), schema = nanoarrow::na_int32(nullable = FALSE))
  root_arr <- nanoarrow::nanoarrow_array_init(nanoarrow::na_struct(list(
    a = nanoarrow::na_int32(nullable = FALSE),
    b = nanoarrow::na_int32(nullable = FALSE),
    geometry = nanoarrow::na_binary(nullable = FALSE)
  ), nullable = TRUE))
  root_arr <- nanoarrow::nanoarrow_array_modify(root_arr, list(
    length = 2L,
    null_count = 1L,
    buffers = list(as.raw(0x02)),
    children = list(a = a_nonnull, b = b_nonnull, geometry = mixed_geom_plain)
  ))
  v_root_null <- tr_from_arrow(nanoarrow::basic_array_stream(list(root_arr)))
  df_root_null <- as.data.frame(v_root_null, geometry = "wkt")
  expect_true(is.na(df_root_null$a[1L]))
  expect_true(is.na(df_root_null$b[1L]))
  expect_true(is.na(df_root_null$geometry[1L]))
  expect_identical(df_root_null$a[2L], 9L)
  expect_identical(df_root_null$b[2L], 9L)
  expect_identical(df_root_null$geometry[2L], "POINT (2 3)")
  expect_identical(terrio:::.env_field(v_root_null, "handle")$geom_type(), "Point")
})

test_that("infer_nanoarrow_schema uses schema-only export and preserves empty native polygons", {
  skip_if_not_installed("nanoarrow")

  v <- tr_vector(
    c("POINT (1 2)", "POINT (3 4)"),
    attrs = data.frame(id = 1:2, label = c("a", "b")),
    crs = "EPSG:4326"
  )

  sch_wkb <- nanoarrow::infer_nanoarrow_schema(v)
  expect_identical(sch_wkb$children$geometry$metadata[["ARROW:extension:name"]], "geoarrow.wkb")

  sch_native <- nanoarrow::infer_nanoarrow_schema(
    v,
    geometry_encoding = "geoarrow",
    coordinates = "interleaved",
    fid_column = "fid"
  )
  expect_identical(names(sch_native$children), c("fid", "id", "label", "geometry"))
  expect_identical(sch_native$children$geometry$metadata[["ARROW:extension:name"]], "geoarrow.point")

  expect_error(nanoarrow::infer_nanoarrow_schema(v, geometry_column = "id"), "collides")
  expect_error(nanoarrow::infer_nanoarrow_schema(v, unused_arg = 1), "Unused")

  sch_active <- nanoarrow::infer_nanoarrow_schema(v)
  expect_error(
    terrio:::tr_vect_arrow_schema_impl(terrio:::.env_field(v, "handle"), sch_active, "wkb", "separated", "geometry", ""),
    "still active"
  )
  nanoarrow::nanoarrow_pointer_release(sch_active)
  expect_false(nanoarrow::nanoarrow_pointer_is_valid(sch_active))
  terrio:::tr_vect_arrow_schema_impl(terrio:::.env_field(v, "handle"), sch_active, "wkb", "separated", "geometry", "")
  expect_true(nanoarrow::nanoarrow_pointer_is_valid(sch_active))

  poly_wkb <- as.raw(c(
    1, 3, 0, 0, 0, 1, 0, 0, 0, 4, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 64, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 64, 0, 0, 0, 0, 0, 0, 0, 64,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0
  ))
  empty_poly_wkb <- as.raw(c(1, 3, 0, 0, 0, 0, 0, 0, 0))
  wkb_col <- nanoarrow::as_nanoarrow_array(
    list(poly_wkb, empty_poly_wkb, NULL),
    schema = nanoarrow::na_binary()
  )
  id_col <- nanoarrow::as_nanoarrow_array(1:3, schema = nanoarrow::na_int32())
  poly_arr <- nanoarrow::nanoarrow_array_init(nanoarrow::na_struct(list(
    id = nanoarrow::infer_nanoarrow_schema(id_col),
    geometry = nanoarrow::infer_nanoarrow_schema(wkb_col)
  )))
  poly_arr <- nanoarrow::nanoarrow_array_modify(poly_arr, list(
    length = 3L,
    children = list(id = id_col, geometry = wkb_col)
  ))
  v_polys <- tr_from_arrow(nanoarrow::basic_array_stream(list(poly_arr)), crs = "EPSG:4326")
  for (coords in c("separated", "interleaved")) {
    for (fmt in c("ipc", "stream")) {
      back <- tr_from_arrow(tr_to_arrow(v_polys, geometry_encoding = "geoarrow", coordinates = coords, format = fmt))
      df <- as.data.frame(back, geometry = "wkt")
      expect_identical(df$id, 1:3)
      expect_identical(df$geometry[2L], "POLYGON EMPTY")
      expect_true(is.na(df$geometry[3L]))
    }
  }
})
