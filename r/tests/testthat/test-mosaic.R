# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

test_that("tr_mosaic() stitches adjacent and overlapping rasters with nodata", {
  r1 <- tr_raster(
    matrix(c(1, 2, 3, 4), 2, 2, byrow = TRUE),
    ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2),
    crs = "EPSG:32610",
    nodata = -9999
  )
  r2 <- tr_raster(
    matrix(c(-9999, 20, 30, -9999), 2, 2, byrow = TRUE),
    ext = c(xmin = 1, ymin = 0, xmax = 3, ymax = 2),
    crs = "EPSG:32610",
    nodata = -9999
  )

  m <- tr_mosaic(list(r1, r2))
  expect_s3_class(m, "terrio_rast")
  expect_identical(dim(m), c(2L, 3L, 1L))
  expect_identical(as.numeric(tr_bounds(m)), c(0, 0, 3, 2))
  # Overlap col 2: r2 has nodata at row 1 (keep r1=2) and 30 at row 2 (overwrite r1=4)
  expect_identical(
    as.matrix(m),
    matrix(c(1, 2, 20, 3, 30, NA_real_), 2, 3, byrow = TRUE)
  )
})

test_that("tr_mosaic() supports VRT output, strip-streamed GeoTIFF/COG, and overwrite", {
  t1 <- tempfile(fileext = ".tif")
  t2 <- tempfile(fileext = ".tif")
  vrt <- tempfile(fileext = ".vrt")
  out_tif <- tempfile(fileext = ".tif")
  rds <- tempfile(fileext = ".rds")
  on.exit(unlink(c(t1, t2, vrt, out_tif, rds)), add = TRUE)

  r1 <- tr_raster(matrix(1:4, 2, 2, byrow = TRUE), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:32610")
  r2 <- tr_raster(matrix(5:8, 2, 2, byrow = TRUE), ext = c(xmin = 2, ymin = 0, xmax = 4, ymax = 2), crs = "EPSG:32610")
  tr_write(r1, t1)
  tr_write(r2, t2)

  mv <- tr_mosaic(c(t1, t2), dst = vrt)
  expect_s3_class(mv, "terrio_rast")
  expect_identical(dim(mv), c(2L, 4L, 1L))
  expect_identical(tr_read(mv), tr_read(tr_mosaic(list(r1, r2))))
  saveRDS(mv, rds)
  expect_identical(tr_read(readRDS(rds)), tr_read(mv))

  # VRT rejects in-memory or session-modified rasters, creation options, remote dst, conflicting dst_crs, and overwriting a source
  expect_error(tr_mosaic(list(r1, r2), dst = tempfile(fileext = ".vrt")), "unmodified path-backed")
  r1_renamed <- tr_raster(t1)
  names(r1_renamed) <- "custom"
  expect_error(tr_mosaic(list(r1_renamed, tr_raster(t2)), dst = tempfile(fileext = ".vrt")), "unmodified path-backed")
  expect_error(tr_mosaic(c(t1, t2), dst = tempfile(fileext = ".vrt"), compress = "DEFLATE"), "creation options")
  expect_error(tr_mosaic(c(t1, t2), dst = "https://example.com/out.vrt"), "local")
  expect_error(tr_mosaic(c(t1, t2), dst = tempfile(fileext = ".vrt"), dst_crs = "EPSG:4326"), "another CRS")
  mv_same_crs <- tr_mosaic(c(t1, t2), dst = vrt, dst_crs = "EPSG:32610", overwrite = TRUE)
  expect_identical(tr_crs(mv_same_crs)$epsg, 32610L)
  expect_error(tr_mosaic(c(vrt, t2), dst = vrt, overwrite = TRUE), "overwrite")

  # Incompatible .vrt suffix and explicit format fail before creating or overwriting dst
  no_create_vrt <- tempfile(fileext = ".vrt")
  existing_vrt <- tempfile(fileext = ".vrt")
  on.exit(unlink(c(no_create_vrt, existing_vrt)), add = TRUE)
  writeLines("<sentinel/>", existing_vrt)
  expect_error(tr_mosaic(c(t1, t2), dst = no_create_vrt, format = "GTiff"), "incompatible")
  expect_false(file.exists(no_create_vrt))
  expect_error(tr_mosaic(c(t1, t2), dst = existing_vrt, format = "GTiff", overwrite = TRUE), "incompatible")
  expect_identical(readLines(existing_vrt), "<sentinel/>")
  expect_error(tr_mosaic(c(t1, t2), dst = out_tif, format = "VRT", overwrite = TRUE), "incompatible")

  # VRT separate + nodata + streamed GeoTIFF with creation options + overwrite guard
  vrt_sep <- tempfile(fileext = ".vrt")
  on.exit(unlink(vrt_sep), add = TRUE)
  mv_sep <- tr_mosaic(c(t1, t2), dst = vrt_sep, separate = TRUE, nodata = 2)
  expect_identical(dim(mv_sep), c(2L, 4L, 2L))
  expect_true(is.na(as.array(mv_sep)[1L, 2L, 1L]))

  mt <- tr_mosaic(list(tr_raster(t1), tr_raster(t2)), dst = out_tif, compress = "DEFLATE", options = c(PREDICTOR = "2"))
  expect_identical(tr_read(mt), tr_read(mv))
  expect_error(tr_mosaic(c(t1, t2), dst = out_tif), "already exists")
  mt2 <- tr_mosaic(c(t1, t2), dst = out_tif, overwrite = TRUE)
  expect_identical(tr_read(mt2), tr_read(mv))
})

test_that("tr_mosaic() preserves dst_crs on unknown-CRS sources and retains band names", {
  u1 <- tr_raster(matrix(1:4, 2, 2), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2))
  names(u1) <- "height"
  m_u <- tr_mosaic(u1, dst_crs = "EPSG:32610")
  expect_identical(tr_crs(m_u)$epsg, 32610L)
  expect_identical(names(m_u), "height")

  t_u1 <- tempfile(fileext = ".tif")
  t_u2 <- tempfile(fileext = ".tif")
  t_stream <- tempfile(fileext = ".tif")
  t_vrt <- tempfile(fileext = ".vrt")
  on.exit(unlink(c(t_u1, t_u2, t_stream, t_vrt)), add = TRUE)

  b1 <- tr_raster(array(1:8, dim = c(2, 2, 2)), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), names = c("elev", "slope"))
  b2 <- tr_raster(array(11:18, dim = c(2, 2, 2)), ext = c(xmin = 2, ymin = 0, xmax = 4, ymax = 2), names = c("elev2", "aspect"))
  tr_write(b1, t_u1)
  tr_write(b2, t_u2)

  m_disk <- tr_mosaic(c(t_u1, t_u2), dst = t_stream, separate = TRUE, bands = 2L, dst_crs = "EPSG:32610")
  expect_identical(tr_crs(m_disk)$epsg, 32610L)
  expect_identical(names(m_disk), c("slope", "aspect"))

  m_vrt <- tr_mosaic(c(t_u1, t_u2), dst = t_vrt, separate = TRUE, bands = 2L, dst_crs = "EPSG:32610")
  expect_identical(tr_crs(m_vrt)$epsg, 32610L)
  expect_identical(names(m_vrt), c("slope", "aspect"))

  # Unknown-CRS first source keeps unknown default when dst_crs is NULL
  known_second <- tr_raster(matrix(5:8, 2, 2), ext = c(xmin = 2, ymin = 0, xmax = 4, ymax = 2), crs = "EPSG:32610")
  m_default_unk <- tr_mosaic(list(u1, known_second))
  expect_true(tr_crs(m_default_unk)$is_empty)

  # Locale-independent fractional nodata formatting under options(OutDec = ",")
  old_dec <- options(OutDec = ",")
  on.exit(options(old_dec), add = TRUE)
  r_dec <- tr_raster(matrix(c(0, -0.5, 1.25, 2.5), 2, 2, byrow = TRUE), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:32610")
  m_dec <- tr_mosaic(r_dec, src_nodata = -0.5, dst_nodata = -0.5)
  mat_dec <- as.matrix(m_dec)
  expect_identical(mat_dec[1L, 1L], 0)
  expect_true(is.na(mat_dec[1L, 2L]))
  expect_identical(mat_dec[2L, 1L], 1.25)
})

test_that("tr_mosaic() supports resolution, res, ext, tap, separate, bands, and cross-CRS", {
  fine <- tr_raster(matrix(1:16, 4, 4, byrow = TRUE), ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:32610")
  coarse <- tr_raster(matrix(10:13, 2, 2, byrow = TRUE), ext = c(xmin = 4, ymin = 0, xmax = 8, ymax = 4), crs = "EPSG:32610")

  expect_identical(as.numeric(tr_res(tr_mosaic(list(fine, coarse), resolution = "highest"))), c(1, 1))
  expect_identical(as.numeric(tr_res(tr_mosaic(list(fine, coarse), resolution = "lowest"))), c(2, 2))
  expect_identical(as.numeric(tr_res(tr_mosaic(list(fine, coarse), res = c(x = 0.5, y = 0.5)))), c(0.5, 0.5))

  tap_m <- tr_mosaic(
    list(fine, coarse),
    resolution = "lowest",
    ext = c(xmin = 0.4, ymin = 0.4, xmax = 7.6, ymax = 3.6),
    target_aligned_pixels = TRUE
  )
  expect_identical(as.numeric(tr_bounds(tap_m)), c(0, 0, 8, 4))

  # CRS-bearing `ext` succeeds when matching and fails when mismatched
  ext_same <- tr_raster(matrix(1, 1, 1), ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:32610")
  expect_identical(as.numeric(tr_bounds(tr_mosaic(list(fine, coarse), resolution = "highest", ext = ext_same))), c(0, 0, 4, 4))
  ext_diff <- tr_raster(matrix(1, 1, 1), ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:4326")
  expect_error(tr_mosaic(list(fine, coarse), ext = ext_diff), "CRS differs")
  expect_error(tr_mosaic("does_not_exist.tif", ext = ext_diff, dst_crs = "EPSG:32610"), "CRS differs")

  b2_a <- tr_raster(array(1:8, dim = c(2, 2, 2)), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:32610")
  b2_b <- tr_raster(array(11:18, dim = c(2, 2, 2)), ext = c(xmin = 2, ymin = 0, xmax = 4, ymax = 2), crs = "EPSG:32610")
  sep <- tr_mosaic(list(b2_a, b2_b), separate = TRUE, bands = 2L)
  expect_identical(dim(sep), c(2L, 4L, 2L))

  wgs <- tr_warp(fine, "EPSG:4326")
  reproj_m <- tr_mosaic(list(fine, wgs), dst_crs = "EPSG:32610")
  expect_identical(tr_crs(reproj_m)$epsg, 32610L)
})

test_that("tr_mosaic() expands tilde paths, preserves tr_assign_crs(), and validates preflight options", {
  expect_error(tr_mosaic(list()), "at least one")
  expect_error(tr_mosaic("does_not_exist.tif", format = "GTiff"), "when `dst` is given")
  expect_error(tr_mosaic("does_not_exist.tif", resolution = "bogus"), "resolution")
  expect_error(tr_mosaic("does_not_exist.tif", res = TRUE), "numeric")
  expect_error(tr_mosaic("does_not_exist.tif", res = c(1, 2)), "named")
  expect_error(tr_mosaic("does_not_exist.tif", dst_crs = "   "), "dst_crs")
  expect_error(tr_mosaic(list(NULL)), "`x` elements")

  # Preserves in-session tr_assign_crs() override instead of reading raw disk CRS
  t_raw <- tempfile(fileext = ".tif")
  out_assigned <- tempfile(fileext = ".tif")
  on.exit(unlink(c(t_raw, out_assigned)), add = TRUE)
  tr_write(tr_raster(matrix(1:4, 2, 2), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:4326"), t_raw)
  r_assigned <- tr_assign_crs(tr_raster(t_raw), "EPSG:32610")
  r_right <- tr_raster(matrix(5:8, 2, 2), ext = c(xmin = 2, ymin = 0, xmax = 4, ymax = 2), crs = "EPSG:32610")
  m_assigned <- tr_mosaic(list(r_assigned, r_right), dst = out_assigned)
  expect_identical(tr_crs(m_assigned)$epsg, 32610L)
  expect_identical(dim(m_assigned), c(2L, 4L, 1L))

  if (.Platform$OS.type == "unix") {
    home_parts <- Filter(nzchar, strsplit(normalizePath(path.expand("~"), winslash = "/"), "/")[[1L]])
    up_to_root <- paste(rep("..", length(home_parts)), collapse = "/")
    to_tilde <- function(p) paste0("~/", up_to_root, p)
    t_out <- tempfile(fileext = ".tif")
    on.exit(unlink(t_out), add = TRUE)
    m_tilde <- tr_mosaic(to_tilde(normalizePath(t_raw, winslash = "/")), dst = to_tilde(t_out))
    expect_true(file.exists(t_out))
    expect_identical(dim(m_tilde), c(2L, 2L, 1L))
  }
})
