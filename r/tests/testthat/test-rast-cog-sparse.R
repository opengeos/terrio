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

test_that("COG write, validation, raw byte I/O, windowing, and overview preview work", {
  mat <- outer(seq_len(64), seq_len(64), function(i, j) as.double(i * 10 + j))
  r <- tr_rast(mat, ext = c(xmin = -105, ymin = 20, xmax = -101, ymax = 24), crs = "EPSG:4326", names = "dem")

  cog_bytes <- tr_write_bytes(r, "scene.tif", cog = TRUE, overviews = c(2L, 4L))
  expect_true(is.raw(cog_bytes) && length(cog_bytes) > 200L)

  val <- tr_validate_cog(cog_bytes)
  expect_true(val$is_valid)

  r_mem <- tr_open_bytes(cog_bytes, "scene.tif")
  expect_identical(dim(r_mem), c(64L, 64L, 1L))

  win <- tr_window(r_mem, col_off = 10L, row_off = 5L, width = 8L, height = 6L)
  expect_identical(dim(win), c(6L, 8L, 1L))
  expect_equal(as.matrix(win, wide = TRUE), mat[6:11, 11:18])

  prev <- tr_preview(r_mem, max_dim = 16L, method = "bilinear")
  expect_identical(dim(prev), c(16L, 16L, 1L))
})

test_that("zero-TLS SparseFile range state machine streams remote COGs in minimal requests", {
  # Use an incompressible multi-block (256x256 float64 = 512 KiB > multiple 64 KiB cache blocks) COG
  set.seed(42L)
  mat <- matrix(rnorm(256L * 256L), nrow = 256L, ncol = 256L)
  r <- tr_rast(mat, ext = c(xmin = 0, ymin = 0, xmax = 256, ymax = 256), crs = "EPSG:3857")
  cog_raw <- tr_write_bytes(r, "remote_cog.tif", cog = TRUE, compress = "NONE", tile_size = 64L, overviews = 2L)
  expect_gt(length(cog_raw), 4L * 65536L)

  n_calls <- 0L
  bytes_served <- 0.0
  spy_fetch <- function(offset, length) {
    n_calls <<- n_calls + 1L
    s1 <- as.integer(offset) + 1L
    s2 <- min(length(cog_raw), as.integer(offset + length))
    chunk <- cog_raw[s1:s2]
    bytes_served <<- bytes_served + length(chunk)
    chunk
  }

  r_remote <- tr_rast(
    "https://example.invalid/remote_cog.tif",
    fetch_fn = spy_fetch,
    file_size = length(cog_raw)
  )
  expect_identical(dim(r_remote), c(256L, 256L, 1L))

  w <- tr_window(r_remote, col_off = 0L, row_off = 0L, width = 16L, height = 16L)
  expect_equal(as.matrix(w, wide = TRUE), mat[1:16, 1:16])
  expect_lte(n_calls, 4L)
  expect_lt(bytes_served, as.double(length(cog_raw)))
})

test_that("tr_pack preserves copy-on-modify on sparse COGs and rehydrates after readRDS", {
  m <- matrix(c(1, NA, 3, 4), nrow = 2, ncol = 2, byrow = TRUE)
  r <- tr_rast(m, ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:4326")
  rp <- tr_pack(r)
  tf <- tempfile(fileext = ".rds")
  on.exit(unlink(tf), add = TRUE)
  saveRDS(rp, tf)

  r_reloaded <- readRDS(tf)
  expect_identical(dim(r_reloaded), c(2L, 2L, 1L))
  expect_equal(as.matrix(r_reloaded, wide = TRUE), m)

  # Packing a live SparseFile remote COG returns an independent byte-backed handle
  # that supports tr_preview / tr_window in the same session while keeping original usable
  mat64 <- outer(seq_len(64L), seq_len(64L), function(i, j) as.double(i + j))
  r64 <- tr_rast(mat64, ext = c(xmin = 0, ymin = 0, xmax = 64, ymax = 64), crs = "EPSG:3857")
  cog_raw <- tr_write_bytes(r64, "remote_pack.tif", cog = TRUE, compress = "NONE", tile_size = 32L, overviews = 2L)
  r_sp <- tr_rast(
    "https://example.invalid/remote_pack.tif",
    fetch_fn = function(off, len) {
      s1 <- as.integer(off) + 1L
      s2 <- min(length(cog_raw), as.integer(off + len))
      cog_raw[s1:s2]
    },
    file_size = length(cog_raw)
  )
  r_sp_packed <- tr_pack(r_sp)
  expect_null(r_sp_packed$path)
  expect_null(r_sp_packed$sparse)
  expect_false(is.null(r_sp$sparse))

  # Same-session preview and window work on both the packed copy and original sparse handle
  expect_identical(dim(tr_preview(r_sp_packed, max_dim = 16L)), c(16L, 16L, 1L))
  expect_equal(as.matrix(tr_window(r_sp_packed, 0L, 0L, 8L, 8L), wide = TRUE), mat64[1:8, 1:8])
  expect_equal(as.matrix(tr_window(r_sp, 8L, 8L, 8L, 8L), wide = TRUE), mat64[9:16, 9:16])
})
