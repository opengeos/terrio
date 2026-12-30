# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

test_that("tr_polygonize handles 4- vs 8-connectedness and interior hole round-trip", {
  # Diagonal checkerboard: 4-connected yields 2 features; 8-connected yields 1.
  diag_m <- matrix(c(1, 0, 0, 1), nrow = 2, ncol = 2, byrow = TRUE)
  r_diag <- tr_raster(diag_m, ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:32610", nodata = 0, datatype = "int16")
  p4 <- tr_polygonize(r_diag, connectedness = 4L)
  p8 <- tr_polygonize(r_diag, connectedness = 8L)
  expect_identical(nrow(as.data.frame(p4)), 2L)
  expect_identical(nrow(as.data.frame(p8)), 1L)
  expect_identical(as.data.frame(p4)$DN, c(1L, 1L))
  expect_identical(tr_crs(p4)$epsg, 32610L)

  # 3x3 ring with interior hole round-trips cleanly through tr_rasterize().
  ring_m <- matrix(
    c(
      1, 1, 1,
      1, 2, 1,
      1, 1, 1
    ),
    nrow = 3,
    ncol = 3,
    byrow = TRUE
  )
  r_ring <- tr_raster(ring_m, ext = c(xmin = 10, ymin = 20, xmax = 13, ymax = 23), crs = "EPSG:32610", datatype = "int16")
  polys <- tr_polygonize(r_ring, field_name = "v")
  df <- as.data.frame(polys)
  expect_identical(nrow(df), 2L)
  expect_identical(sort(df$v), c(1L, 2L))
  expect_equal(as.numeric(tr_bounds(polys)), c(10, 20, 13, 23))

  burned <- tr_rasterize(polys, attribute = "v", like = r_ring, datatype = "int16")
  expect_identical(unname(as.matrix(burned)), ring_m)
})

test_that("tr_polygonize selects bands on lazy/eager inputs and respects layer_name", {
  b1 <- matrix(1, 2, 2)
  b2 <- matrix(c(5, 6, 5, 6), 2, 2, byrow = TRUE)
  stack <- array(c(b1, b2), dim = c(2L, 2L, 2L))
  r <- tr_raster(stack, ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:32610", datatype = "int16")

  tif <- tempfile(fileext = ".tif")
  on.exit(unlink(tif), add = TRUE)
  tr_write(r, tif)

  for (input in list(r, tif, tr_raster(tif), tr_raster(tif, lazy = FALSE))) {
    out <- tr_polygonize(input, band = 2L, field_name = "cls", layer_name = "classes")
    expect_identical(tr_list_layers(out), "classes")
    expect_identical(sort(as.data.frame(out)$cls), c(5L, 6L))
  }

  expect_identical(tr_list_layers(tr_polygonize(r)), "polygonized")
  expect_error(tr_polygonize(tif, band = 3L), "band")
  expect_error(tr_polygonize(tr_raster(tif, lazy = FALSE), band = 3L), "band")
})

test_that("tr_polygonize supports ignore_nodata, masks, and self-masking", {
  m <- matrix(c(1, -99, 2, 1), nrow = 2, ncol = 2, byrow = TRUE)
  r <- tr_raster(m, ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:3857", nodata = -99, datatype = "int16")

  expect_identical(sort(as.data.frame(tr_polygonize(r))$DN), c(1L, 1L, 2L))
  expect_identical(sort(as.data.frame(tr_polygonize(r, ignore_nodata = TRUE))$DN), c(-99L, 1L, 1L, 2L))

  lgl_mask <- matrix(c(TRUE, FALSE, FALSE, TRUE), 2, 2, byrow = TRUE)
  expect_identical(as.data.frame(tr_polygonize(r, mask = lgl_mask))$DN, c(1L, 1L))

  num_mask <- matrix(c(1, NA, 0, 1), 2, 2, byrow = TRUE)
  expect_identical(as.data.frame(tr_polygonize(r, mask = num_mask))$DN, c(1L, 1L))

  # NA in a numeric or logical mask must omit a valid (non-nodata) source pixel.
  r_valid <- tr_raster(matrix(c(1, 2, 3, 4), 2, 2, byrow = TRUE), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:3857", datatype = "int16")
  expect_identical(sort(as.data.frame(tr_polygonize(r_valid, mask = num_mask))$DN), c(1L, 4L))
  expect_identical(sort(as.data.frame(tr_polygonize(r_valid, mask = matrix(c(TRUE, NA, FALSE, TRUE), 2, 2, byrow = TRUE)))$DN), c(1L, 4L))

  # Multi-band lazy mask uses band 1 only.
  mask_tif <- tempfile(fileext = ".tif")
  on.exit(unlink(mask_tif), add = TRUE)
  mask_arr <- array(c(ifelse(lgl_mask, 255, 0), matrix(0, 2, 2)), dim = c(2L, 2L, 2L))
  tr_write(tr_raster(mask_arr, ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), datatype = "uint8"), mask_tif)
  expect_identical(as.data.frame(tr_polygonize(r, mask = mask_tif))$DN, c(1L, 1L))

  # Self-masking must not deadlock on Mutex locks (both eager and lazy).
  r_u8 <- tr_raster(matrix(c(0, 3, 3, 0), 2, 2, byrow = TRUE), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), datatype = "uint8")
  expect_identical(as.data.frame(tr_polygonize(r_u8, mask = r_u8))$DN, c(3L, 3L))
  self_tif <- tempfile(fileext = ".tif")
  on.exit(unlink(self_tif), add = TRUE)
  tr_write(r_u8, self_tif)
  lazy_u8 <- tr_raster(self_tif)
  expect_identical(as.data.frame(tr_polygonize(lazy_u8, mask = lazy_u8))$DN, c(3L, 3L))
})

test_that("tr_polygonize writes dst, handles overwrite/append/sibling layers, and survives saveRDS", {
  r <- tr_raster(matrix(c(1, 2, 2, 1), 2, 2, byrow = TRUE), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:32610", datatype = "int16")
  fgb <- tempfile(fileext = ".fgb")
  gpkg <- tempfile(fileext = ".gpkg")
  rds <- tempfile(fileext = ".rds")
  on.exit(unlink(c(fgb, gpkg, rds)), add = TRUE)

  out_fgb <- tr_polygonize(r, dst = fgb)
  expect_true(file.exists(fgb))
  expect_identical(tr_list_layers(out_fgb), sub("\\.fgb$", "", basename(fgb)))
  expect_identical(nrow(as.data.frame(out_fgb)), 4L)
  expect_identical(nrow(as.data.frame(tr_vector(fgb))), 4L)

  saveRDS(tr_vector(fgb), rds)
  expect_identical(nrow(as.data.frame(readRDS(rds))), 4L)

  expect_error(tr_polygonize(r, dst = fgb), "already exists")
  out_ow <- tr_polygonize(r, dst = fgb, connectedness = 8L, overwrite = TRUE)
  expect_identical(nrow(as.data.frame(out_ow)), 2L)
  expect_identical(nrow(as.data.frame(tr_vector(fgb))), 2L)

  # Multi-layer GeoPackage: sibling layer stays intact on overwrite/append.
  tr_polygonize(r, dst = gpkg, layer_name = "keep_me")
  tr_polygonize(r, dst = gpkg, layer_name = "poly_lyr", append = TRUE)
  expect_true(all(c("keep_me", "poly_lyr") %in% tr_list_layers(gpkg)))
  expect_identical(nrow(as.data.frame(tr_vector(gpkg, layer = "poly_lyr"))), 4L)

  tr_polygonize(r, dst = gpkg, layer_name = "poly_lyr", append = TRUE)
  expect_identical(nrow(as.data.frame(tr_vector(gpkg, layer = "poly_lyr"))), 8L)

  tr_polygonize(r, dst = gpkg, layer_name = "poly_lyr", connectedness = 8L, overwrite = TRUE)
  expect_true("keep_me" %in% tr_list_layers(gpkg))
  expect_identical(nrow(as.data.frame(tr_vector(gpkg, layer = "poly_lyr"))), 2L)

  expect_error(tr_polygonize(r, format = "GeoJSON"), "when `dst` is given")
  expect_error(tr_polygonize(r, append = TRUE), "when `dst` is given")
  expect_error(tr_polygonize(r, overwrite = TRUE), "when `dst` is given")
  expect_error(tr_polygonize(r, options = c(SPATIAL_INDEX = "NO")), "when `dst` is given")
})

test_that("tr_polygonize refuses complex rasters and invalid arguments", {
  r <- tr_raster(matrix(c(1, 2, 3, 4), 2, 2))
  expect_error(tr_polygonize(r, 2), "non-empty file path")
  expect_error(tr_polygonize(r, band = 0), "1-based integer")
  expect_error(tr_polygonize(r, band = NA), "1-based integer")
  expect_error(tr_polygonize(r, field_name = ""), "non-empty")
  expect_error(tr_polygonize(r, layer_name = ""), "non-empty")
  expect_error(tr_polygonize(r, connectedness = 6), "4.*8")
  expect_error(tr_polygonize(r, ignore_nodata = 1), "`TRUE` or `FALSE`")
  expect_error(tr_polygonize(r, append = 1), "`TRUE` or `FALSE`")
  expect_error(tr_polygonize(r, overwrite = NA), "`TRUE` or `FALSE`")
  expect_error(tr_polygonize(r, dst = tempfile(fileext = ".fgb"), append = TRUE, overwrite = TRUE), "cannot both")

  cplx <- tempfile(fileext = ".tif")
  on.exit(unlink(cplx), add = TRUE)
  tags <- rbind(
    c(256, 3, 1, 2), c(257, 3, 1, 1), c(258, 3, 1, 64), c(259, 3, 1, 1), c(262, 3, 1, 1),
    c(273, 4, 1, 0), c(277, 3, 1, 1), c(278, 3, 1, 1), c(279, 4, 1, 16), c(339, 3, 1, 6)
  )
  tags[tags[, 1] == 273, 4] <- 8 + 2 + nrow(tags) * 12 + 4
  con <- file(cplx, "wb")
  writeBin(charToRaw("II"), con)
  writeBin(42L, con, size = 2, endian = "little")
  writeBin(8L, con, size = 4, endian = "little")
  writeBin(nrow(tags), con, size = 2, endian = "little")
  for (i in seq_len(nrow(tags))) {
    writeBin(as.integer(tags[i, 1:2]), con, size = 2, endian = "little")
    writeBin(as.integer(tags[i, 3:4]), con, size = 4, endian = "little")
  }
  writeBin(0L, con, size = 4, endian = "little")
  writeBin(c(1, 100, 2, 100), con, size = 4, endian = "little")
  close(con)
  for (lazy in c(TRUE, FALSE)) {
    expect_error(tr_polygonize(tr_raster(cplx, lazy = lazy)), "real-valued")
  }
})
