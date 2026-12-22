# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

test_that("wk::as_wkb() keeps each feature's coordinates, order and CRS", {
  skip_if_not_installed("wk")
  v <- tr_vector(c("POINT (-99.13 19.43)", "LINESTRING (0 0, 1 2)", "POINT (10 20)"),
                 crs = "EPSG:4326")
  w <- wk::as_wkb(v)
  expect_s3_class(w, "wk_wkb")
  expect_identical(length(w), 3L)
  expect_identical(
    as.character(wk::as_wkt(w)),
    c("POINT (-99.13 19.43)", "LINESTRING (0 0, 1 2)", "POINT (10 20)")
  )
  expect_identical(tr_crs(as_terrio(w))$epsg, 4326L)
})

test_that("wk functions built on wk_handle() read a terrio_vect directly", {
  skip_if_not_installed("wk")
  v <- tr_vector(c("POINT (1 2)", "POINT (3 5)"), crs = "EPSG:3857")
  coords <- wk::wk_coords(v)
  expect_identical(coords$x, c(1, 3))
  expect_identical(coords$y, c(2, 5))
  bb <- unclass(wk::wk_bbox(v))
  expect_identical(c(bb$xmin, bb$ymin, bb$xmax, bb$ymax), c(1, 2, 3, 5))
  expect_false(is.null(wk::wk_crs(v)))
})

test_that("a layer without a CRS gives wk no CRS", {
  skip_if_not_installed("wk")
  v <- tr_vector("POINT (1 2)")
  expect_null(wk::wk_crs(v))
  expect_null(wk::wk_crs(wk::as_wkb(v)))
})

test_that("as_terrio() reads wkb, wkt and xy vectors with their coordinates and CRS", {
  skip_if_not_installed("wk")
  from_wkt <- as_terrio(wk::wkt(c("POINT (1 2)", "POINT (3 4)"), crs = "EPSG:4326"))
  expect_s3_class(from_wkt, "terrio_vect")
  expect_identical(dim(from_wkt)[1L], 2L)
  expect_identical(tr_crs(from_wkt)$epsg, 4326L)
  expect_identical(as.character(wk::as_wkt(from_wkt)), c("POINT (1 2)", "POINT (3 4)"))

  from_xy <- as_terrio(wk::xy(c(10, 30), c(20, 40)))
  expect_identical(wk::wk_coords(from_xy)$x, c(10, 30))
  expect_identical(wk::wk_coords(from_xy)$y, c(20, 40))
  expect_true(isTRUE(tr_crs(from_xy)$is_empty))

  from_wkb <- as_terrio(wk::as_wkb(wk::wkt("LINESTRING (0 0, 5 5)")))
  expect_identical(as.character(wk::as_wkt(from_wkb)), "LINESTRING (0 0, 5 5)")

  from_rct <- as_terrio(wk::rct(0, 1, 2, 3, crs = "EPSG:4326"))
  expect_s3_class(from_rct, "terrio_vect")
  expect_identical(dim(from_rct)[1L], 1L)
  expect_identical(tr_crs(from_rct)$epsg, 4326L)
  expect_identical(as.numeric(tr_bounds(from_rct)), c(0, 1, 2, 3))

  from_crc <- tr_vector(wk::crc(5, 6, 2, crs = "EPSG:3857"))
  expect_s3_class(from_crc, "terrio_vect")
  expect_identical(dim(from_crc)[1L], 1L)
  expect_identical(tr_crs(from_crc)$epsg, 3857L)
  expect_equal(as.numeric(tr_bounds(from_crc)), c(3, 4, 7, 8), tolerance = 1e-6)
})

test_that("tr_vector() and tr_clip() accept wk vectors preserving and overriding CRS", {
  skip_if_not_installed("wk")
  wkt_in <- wk::wkt(c("POINT (1 2)", "POINT (3 4)"), crs = "EPSG:4326")
  v <- tr_vector(wkt_in)
  expect_s3_class(v, "terrio_vect")
  expect_identical(tr_crs(v)$epsg, 4326L)

  v_attrs <- tr_vector(wkt_in, attrs = data.frame(id = 10:11), layer = "sites")
  expect_identical(tr_list_layers(v_attrs), "sites")
  expect_identical(as.data.frame(v_attrs)$id, 10:11)
  expect_identical(tr_crs(v_attrs)$epsg, 4326L)
  expect_error(
    tr_vector(wkt_in, attrs = data.frame(id = 1L)),
    "nrow\\(attrs\\)"
  )

  v_override <- tr_vector(wk::xy(10, 20, crs = "EPSG:4326"), crs = "EPSG:3857")
  expect_identical(tr_crs(v_override)$epsg, 3857L)

  v_crs_override_invalid <- tr_vector(wk::wkt("POINT (1 2)", crs = "NOT_A_VALID_CRS"), crs = "EPSG:3857")
  expect_identical(tr_crs(v_crs_override_invalid)$epsg, 3857L)

  empty_v <- as_terrio(wk::wkb())
  expect_identical(dim(empty_v), c(0L, 0L))
  expect_true(isTRUE(tr_crs(empty_v)$is_empty))

  r <- tr_raster(matrix(seq_len(100), 10, 10, byrow = TRUE),
                 ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10),
                 crs = "EPSG:4326")
  wk_poly <- wk::wkt("POLYGON ((2 2, 8 2, 8 8, 2 8, 2 2))", crs = "EPSG:4326")
  rc <- tr_clip(r, wk_poly, mask = TRUE)
  expect_identical(dim(rc), c(6L, 6L, 1L))

  rw <- tr_warp(r, cutline = wk_poly, crop_to_cutline = TRUE)
  expect_identical(dim(rw), c(6L, 6L, 1L))

  zs <- as.data.frame(tr_zonal_stats(wk_poly, r, stats = "mean"))
  expect_identical(nrow(zs), 1L)
  expect_true(is.finite(zs$raster1_b1_mean))
})

test_that("a custom PROJ CRS without an authority code still reaches wk_crs()", {
  skip_if_not_installed("wk")
  v <- tr_vector("POINT (500000 4100000)", crs = "+proj=utm +zone=33 +datum=WGS84 +type=crs")
  crs_out <- wk::wk_crs(v)
  expect_type(crs_out, "character")
  expect_true(nzchar(crs_out))
  w <- wk::as_wkb(v)
  expect_false(is.null(wk::wk_crs(w)))
  back <- as_terrio(w)
  expect_false(isTRUE(tr_crs(back)$is_empty))
  expect_lte(max(abs(c(wk::wk_coords(back)$x - 500000, wk::wk_coords(back)$y - 4100000))), 1e-9)
})

test_that("missing geometries stay missing and aligned through wk", {
  skip_if_not_installed("wk")
  v <- tr_vector(c(NA_character_, "POINT (1 2)"), attrs = data.frame(id = 1:2))
  w <- wk::as_wkb(v)
  expect_identical(is.na(w), c(TRUE, FALSE))
  expect_identical(as.character(wk::as_wkt(w))[2L], "POINT (1 2)")

  back <- as_terrio(w)
  expect_identical(dim(back)[1L], 2L)
  expect_identical(is.na(wk::as_wkb(back)), c(TRUE, FALSE))
})
