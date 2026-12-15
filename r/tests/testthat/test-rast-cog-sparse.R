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
