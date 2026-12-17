# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

test_that("matrix and 3D array rasters preserve exact cell layout and metadata", {
  m <- matrix(as.double(1:12), nrow = 3, ncol = 4, byrow = TRUE)
  r <- tr_rast(m, ext = c(xmin = -100, ymin = 18, xmax = -96, ymax = 21), crs = "EPSG:4326", names = "bio1")

  expect_s3_class(r, "terrio_rast")
  expect_identical(dim(r), c(3L, 4L, 1L))
  expect_identical(names(r), "bio1")
  expect_equal(as.double(tr_ext(r)), c(-100, 18, -96, 21))
  expect_equal(as.double(tr_res(r)), c(1, 1))
  expect_identical(tr_crs(r)$epsg, 4326L)
  expect_equal(as.matrix(r, wide = TRUE), m)

  arr <- array(as.double(1:24), dim = c(3, 4, 2))
  r3 <- tr_rast(arr, ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 3), crs = "EPSG:4326", names = c("b1", "b2"))
  expect_identical(dim(r3), c(3L, 4L, 2L))
  out_arr <- as.array(r3)
  expect_equal(as.numeric(out_arr), as.numeric(arr))
  expect_identical(dimnames(out_arr)[[3L]], c("b1", "b2"))

  sub_b2 <- r3[["b2"]]
  expect_identical(dim(sub_b2), c(3L, 4L, 1L))
  expect_equal(as.numeric(as.array(sub_b2)), as.numeric(arr[, , 2]))
})

test_that("COG write, lazy reopen and windowing work", {
  mat <- outer(seq_len(64), seq_len(64), function(i, j) as.double(i * 10 + j))
  r <- tr_rast(mat, ext = c(xmin = -105, ymin = 20, xmax = -101, ymax = 24), crs = "EPSG:4326", names = "dem")

  tf <- tempfile(fileext = ".tif")
  on.exit(unlink(tf), add = TRUE)
  tr_write(r, tf, cog = TRUE, overviews = c(2L, 4L))
  r_lazy <- tr_rast(tf)
  expect_identical(dim(r_lazy), c(64L, 64L, 1L))

  win <- tr_window(r_lazy, col = 11L, row = 6L, width = 8L, height = 6L)
  expect_identical(dim(win), c(6L, 8L, 1L))
  expect_equal(as.matrix(win, wide = TRUE), mat[6:11, 11:18])
})

test_that("after readRDS, file-backed rasters reopen and in-memory rasters give a clear error", {
  m <- matrix(c(1, NA, 3, 4), nrow = 2, ncol = 2, byrow = TRUE)
  r <- tr_rast(m, ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:4326")
  tif <- tempfile(fileext = ".tif")
  rds <- tempfile(fileext = ".rds")
  on.exit(unlink(c(tif, rds)), add = TRUE)

  saveRDS(r, rds)
  expect_error(dim(readRDS(rds)), "built in memory")

  tr_write(r, tif)
  saveRDS(tr_rast(tif), rds)
  r_reloaded <- readRDS(rds)
  expect_identical(dim(r_reloaded), c(2L, 2L, 1L))
  expect_equal(as.matrix(r_reloaded, wide = TRUE), m)
})

test_that("windows are 1-based, writes keep existing files and warps default to nearest, as in GDAL", {
  m <- matrix(as.double(1:16), 4, 4, byrow = TRUE)
  r <- tr_rast(m, ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:3857")

  expect_equal(as.matrix(tr_window(r, col = 1L, row = 1L, width = 2L, height = 2L), wide = TRUE), m[1:2, 1:2])
  expect_error(tr_window(r, col = 0L, row = 1L, width = 2L, height = 2L), "1-based")

  tf <- tempfile(fileext = ".tif")
  on.exit(unlink(tf), add = TRUE)
  tr_write(r, tf)
  expect_error(tr_write(r, tf), "already exists")
  expect_no_error(tr_write(r, tf, overwrite = TRUE))

  half <- tr_warp(r, res = 0.5)
  expect_true(all(tr_values(half) %in% as.double(1:16)))
})

test_that("tr_ext of a rotated lazy grid covers all four corners", {
  # 10 x 5 uint8 GeoTIFF whose ModelTransformation is gt = (100, 2, 1, 200, 1, -2).
  entry <- function(tag, type, count, value) {
    c(writeBin(as.integer(tag), raw(), size = 2), writeBin(as.integer(type), raw(), size = 2),
      writeBin(as.integer(count), raw(), size = 4), writeBin(as.integer(value), raw(), size = 4))
  }
  tags <- list(
    entry(256, 3, 1, 10), entry(257, 3, 1, 5), entry(258, 3, 1, 8), entry(259, 3, 1, 1),
    entry(262, 3, 1, 1), entry(273, 4, 1, 8), entry(277, 3, 1, 1), entry(278, 3, 1, 5),
    entry(279, 4, 1, 50), entry(34264, 12, 16, 184)
  )
  matrix16 <- c(2, 1, 0, 100, 1, -2, 0, 200, 0, 0, 0, 0, 0, 0, 0, 1)
  bytes <- c(
    charToRaw("II"), writeBin(42L, raw(), size = 2), writeBin(58L, raw(), size = 4),
    as.raw(1:50),
    writeBin(length(tags), raw(), size = 2), unlist(tags), writeBin(0L, raw(), size = 4),
    writeBin(matrix16, raw())
  )
  tf <- tempfile(fileext = ".tif")
  writeBin(bytes, tf)

  expect_equal(as.double(tr_ext(tr_rast(tf))), c(100, 190, 125, 210))
})

test_that("tr_crs of EPSG:4326 reports Python's crs_info fields", {
  crs <- tr_crs("EPSG:4326")
  python_keys <- c("epsg", "esri", "authority", "wkt", "proj4", "name", "is_geographic", "axes", "projjson")
  expect_setequal(setdiff(names(crs), "is_empty"), python_keys)
  expect_identical(crs$name, "WGS 84")
  expect_identical(crs$epsg, 4326L)
  expect_identical(crs$authority, c("EPSG", "4326"))
  expect_true(crs$is_geographic)
  expect_false(crs$is_empty)
  expect_identical(names(crs$axes), c("name", "abbrev", "direction", "unit_name", "unit_conversion_factor"))
  expect_identical(nrow(crs$axes), 2L)
  expect_true(nzchar(crs$projjson))
  expect_true(nzchar(crs$proj4))
  expect_match(crs$proj4, "^\\+proj=longlat")
  expect_output(print(crs), "EPSG:4326")
})

test_that("tr_crs of an empty CRS prints as empty with NA codes", {
  crs <- tr_crs("")
  expect_true(crs$is_empty)
  expect_true(is.na(crs$epsg))
  expect_true(is.na(crs$authority))
  expect_identical(nrow(crs$axes), 0L)
  expect_output(print(crs), "<terrio_crs: empty>", fixed = TRUE)
})

test_that("a raster in EPSG:4326 prints its EPSG code as the CRS", {
  r <- tr_rast(matrix(1, 2, 2), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:4326")
  expect_output(print(r), "coord. ref.: EPSG:4326", fixed = TRUE)
  expect_output(print(tr_crs(r)), "<terrio_crs: EPSG:4326>", fixed = TRUE)
})

test_that("a CRS from a PROJ string does not print as unknown", {
  crs <- tr_crs("+proj=utm +zone=33 +datum=WGS84")
  expect_false(crs$is_empty)
  out <- paste(capture.output(print(crs)), collapse = "\n")
  expect_false(grepl("unknown", out, ignore.case = TRUE))
  r <- tr_rast(matrix(1, 2, 2), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "+proj=utm +zone=33 +datum=WGS84")
  out_r <- paste(capture.output(print(r)), collapse = "\n")
  expect_false(grepl("unknown", out_r, ignore.case = TRUE))
  expect_match(out_r, "coord. ref.: custom CRS", fixed = TRUE)
  expect_false(grepl("(none)", out_r, fixed = TRUE))
})

test_that("tr_crs of OGC:CRS84 keeps longitude first in its axes", {
  expect_identical(tr_crs("OGC:CRS84")$axes$abbrev[1L], "Lon")
})
