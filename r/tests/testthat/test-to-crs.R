# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

test_that("tr_to_crs() reprojects points, lines, and polygons accurately and preserves attributes", {
  pts <- tr_vector(
    c("POINT (-99.1332 19.4326)", "POINT (-98.2063 19.0414)"),
    attrs = data.frame(city = c("CDMX", "Puebla"), id = 1:2),
    crs = "EPSG:4326",
    layer = "cities"
  )
  pts_m <- tr_to_crs(pts, "EPSG:3857")
  expect_s3_class(pts_m, "terrio_vect")
  expect_identical(tr_crs(pts_m)$epsg, 3857L)
  expect_identical(dim(pts_m), c(2L, 2L))
  expect_identical(tr_list_layers(pts_m), "cities")
  expect_identical(as.data.frame(pts_m)$city, c("CDMX", "Puebla"))
  expect_identical(as.data.frame(pts_m)$id, 1:2)

  # Coordinates match tr_transform_points()
  expected <- tr_transform_points(
    data.frame(x = c(-99.1332, -98.2063), y = c(19.4326, 19.0414)),
    "EPSG:4326", "EPSG:3857"
  )
  parse_pt_xy <- function(v) {
    wkt <- as.data.frame(v, geometry = "wkt")$geometry
    coords <- regmatches(wkt, gregexpr("[-+]?[0-9]*\\.?[0-9]+(?:[eE][-+]?[0-9]+)?", wkt))
    do.call(rbind, lapply(coords, as.numeric))
  }
  got <- parse_pt_xy(pts_m)
  expect_lte(max(abs(got[, 1L] - expected$x)), 1e-7)
  expect_lte(max(abs(got[, 2L] - expected$y)), 1e-7)

  # Round-trip back to EPSG:4326
  pts_back <- parse_pt_xy(tr_to_crs(pts_m, "EPSG:4326"))
  expect_lte(max(abs(pts_back[, 1L] - c(-99.1332, -98.2063))), 1e-7)
  expect_lte(max(abs(pts_back[, 2L] - c(19.4326, 19.0414))), 1e-7)

  # Lines and polygons
  poly <- tr_vector(
    c("LINESTRING (-100 20, -99 21)", "POLYGON ((-100 19, -99 19, -99 20, -100 20, -100 19))"),
    crs = "EPSG:4326"
  )
  poly_m <- tr_to_crs(poly, "EPSG:3857")
  expect_identical(tr_crs(poly_m)$epsg, 3857L)
  expect_identical(dim(poly_m), c(2L, 0L))
  poly_back <- tr_to_crs(poly_m, "EPSG:4326")
  expect_equal(as.numeric(tr_bounds(poly_back)), c(-100, 19, -99, 21), tolerance = 1e-7)
})

test_that("tr_to_crs() preserves missing geometries and validates inputs", {
  v <- tr_vector(c(NA_character_, "POINT (1 2)"), attrs = data.frame(id = 1:2), crs = "EPSG:4326")
  vm <- tr_to_crs(v, "EPSG:3857")
  wkt <- as.data.frame(vm, geometry = "wkt")$geometry
  expect_true(is.na(wkt[1L]))
  expect_true(grepl("^POINT ", wkt[2L]))

  no_crs <- tr_vector("POINT (1 2)")
  expect_error(tr_to_crs(no_crs, "EPSG:3857"))
  expect_error(tr_to_crs(v, ""), "non-empty")
  expect_error(tr_to_crs(v, NA_character_), "non-empty")
  expect_error(tr_to_crs(v, "NOT_A_VALID_CRS"))
})

test_that("tr_to_crs() coerces sf, SpatVector, and wk inputs", {
  skip_if_not_installed("sf")
  sf_pt <- sf::st_as_sf(data.frame(x = -99, y = 19, name = "a"), coords = c("x", "y"), crs = 4326)
  vm <- tr_to_crs(sf_pt, "EPSG:3857")
  expect_s3_class(vm, "terrio_vect")
  expect_identical(tr_crs(vm)$epsg, 3857L)
  expect_identical(as.data.frame(vm)$name, "a")

  if (requireNamespace("terra", quietly = TRUE)) {
    sv <- terra::vect("POINT (-99 19)", crs = "EPSG:4326")
    vm2 <- tr_to_crs(sv, "EPSG:3857")
    expect_identical(tr_crs(vm2)$epsg, 3857L)
  }

  if (requireNamespace("wk", quietly = TRUE)) {
    wk_pt <- wk::wkt("POINT (-99 19)", crs = "EPSG:4326")
    vm3 <- tr_to_crs(wk_pt, "EPSG:3857")
    expect_identical(tr_crs(vm3)$epsg, 3857L)
  }
})

test_that("tr_to_crs() reprojects the active multi-layer dataset layer and behaves as derived in-memory on readRDS()", {
  kml <- tempfile(fileext = ".kml")
  rds <- tempfile(fileext = ".rds")
  on.exit(unlink(c(kml, rds)), add = TRUE)

  writeLines(paste0(
    '<?xml version="1.0" encoding="UTF-8"?>',
    '<kml xmlns="http://www.opengis.net/kml/2.2"><Document>',
    '<Folder><name>layer_a</name><Placemark><name>a</name><Point><coordinates>1,2</coordinates></Point></Placemark></Folder>',
    '<Folder><name>layer_b</name><Placemark><name>b</name><Point><coordinates>-99,19</coordinates></Point></Placemark></Folder>',
    '</Document></kml>'
  ), kml)

  v_b <- tr_vector(kml, layer = "layer_b")
  v_b_3857 <- tr_to_crs(v_b, "EPSG:3857")
  expect_identical(tr_list_layers(v_b_3857), "layer_b")
  expect_identical(tr_crs(v_b_3857)$epsg, 3857L)
  expect_identical(as.data.frame(v_b_3857)$Name, "b")

  saveRDS(v_b_3857, rds)
  reloaded <- readRDS(rds)
  expect_error(dim(reloaded), "did not survive")
})
