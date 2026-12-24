# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

test_that("tr_fill_nodata matches Python fill_nodata API and Float32 GDAL rounding", {
  m <- matrix(c(0, 1, 2, 3, -9999, 5, 6, 7, 8), nrow = 3, ncol = 3, byrow = TRUE)
  ext <- c(xmin = 100, ymin = 194, xmax = 106, ymax = 200)
  src <- tr_raster(m, ext = ext, crs = "EPSG:32610", nodata = -9999, datatype = "float32", names = "dem")

  dst <- tempfile(fileext = ".tif")
  rds <- tempfile(fileext = ".rds")
  on.exit(unlink(c(dst, rds)), add = TRUE)

  out <- tr_fill_nodata(src, dst = dst, max_distance = 1)
  expect_true(file.exists(dst))
  if (requireNamespace("jsonlite", quietly = TRUE)) {
    expect_true(tr_info(out)$driver == "GTiff")
    expect_identical(tr_info(out)$bands$data_type, "Float32")
    expect_identical(tr_info(out)$bands$nodata, -9999)
  }
  expect_identical(names(out), "dem")
  expect_identical(tr_crs(out)$epsg, 32610L)
  expect_equal(as.numeric(tr_bounds(out)), as.numeric(ext))

  vals <- unname(as.matrix(out))
  expect_equal(vals[2, 2], 13 / 3, tolerance = 1e-6)
  expect_identical(vals[-5L], m[-5L])
  expect_identical(unname(as.matrix(tr_raster(dst))), vals)

  saveRDS(out, rds)
  rehydrated <- readRDS(rds)
  expect_identical(unname(as.matrix(rehydrated)), vals)

  # Source remains untouched.
  expect_true(is.na(as.matrix(src)[2, 2]))

  nearest <- tr_fill_nodata(src, interpolation = "nearest")
  expect_identical(as.matrix(nearest)[2, 2], 1)
  expect_identical(
    unname(as.matrix(tr_fill_nodata(src, interpolation = "NEAREST"))),
    unname(as.matrix(nearest))
  )
  expect_identical(
    unname(as.matrix(tr_fill_nodata(src, max_distance = 1, interpolation = c("inv_dist", "nearest")))),
    vals
  )

  # An all-zero mask leaves the hole unfilled (returned as NA in R).
  zero_mask <- matrix(0, 3, 3)
  expect_identical(unname(as.matrix(tr_fill_nodata(src, mask = zero_mask))), unname(as.matrix(src)))
})

test_that("tr_fill_nodata reproduces GDAL nearest search fringe", {
  a <- matrix(-9999, nrow = 4, ncol = 4)
  a[1, 1] <- 8
  src <- tr_raster(a, ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:32610", nodata = -9999, datatype = "float32")
  out <- unname(as.matrix(tr_fill_nodata(src, interpolation = "nearest", max_distance = 2)))
  expected <- matrix(
    c(
      8, 8, 8, NA,
      8, 8, 0, NA,
      8, 0, 0, NA,
      NA, NA, NA, NA
    ),
    nrow = 4,
    ncol = 4,
    byrow = TRUE
  )
  expect_identical(out, expected)
})

test_that("tr_fill_nodata fills selected band across lazy and eager sources and smooths 3+ rows", {
  a <- matrix(
    c(
      1, 2, 3,
      4, NaN, 6,
      7, 8, 9
    ),
    nrow = 3,
    ncol = 3,
    byrow = TRUE
  )
  a[1, 1] <- 1.123456789
  a[3, 3] <- 9.987654321
  stack <- array(c(matrix(0, 3, 3), a), dim = c(3L, 3L, 2L))
  ext <- c(xmin = 100, ymin = 194, xmax = 106, ymax = 200)
  src <- tr_raster(stack, ext = ext, crs = "EPSG:32610", names = c("zero", "elev"))

  tif <- tempfile(fileext = ".tif")
  on.exit(unlink(tif), add = TRUE)
  tr_write(src, tif)

  unsmoothed <- unname(as.matrix(tr_fill_nodata(src, band = 2L, smoothing_iterations = 0L)))
  for (input in list(src, tif, tr_raster(tif), tr_raster(tif, lazy = FALSE))) {
    out <- tr_fill_nodata(input, band = 2L, smoothing_iterations = 2L)
    expect_identical(dim(out), c(3L, 3L, 1L))
    expect_identical(names(out), "elev")
    vals <- unname(as.matrix(out))
    expect_identical(vals[1, 1], a[1, 1])
    expect_identical(vals[3, 3], a[3, 3])
    expect_false(anyNA(vals))
    expect_false(isTRUE(all.equal(vals[2, 2], unsmoothed[2, 2])))
    pass1 <- (sum(a, na.rm = TRUE) + unsmoothed[2, 2]) / 9
    pass2 <- (sum(a, na.rm = TRUE) + pass1) / 9
    expect_equal(vals[2, 2], pass2, tolerance = 1e-5)
  }

  expect_error(tr_fill_nodata(tif, band = 3L), "band")
  expect_error(tr_fill_nodata(tr_raster(tif, lazy = FALSE), band = 3L), "band")
})

test_that("tr_fill_nodata applies 3x3 smoothing iterations to filled interior pixels", {
  m <- matrix(c(0, 1, 2, 3, -9999, 5, 6, 7, 8), nrow = 3, ncol = 3, byrow = TRUE)
  src <- tr_raster(m, ext = c(xmin = 0, ymin = 0, xmax = 3, ymax = 3), crs = "EPSG:32610", nodata = -9999, datatype = "float32")

  unsmoothed <- unname(as.matrix(tr_fill_nodata(src, max_distance = 1, smoothing_iterations = 0L)))
  smoothed1 <- unname(as.matrix(tr_fill_nodata(src, max_distance = 1, smoothing_iterations = 1L)))
  smoothed2 <- unname(as.matrix(tr_fill_nodata(src, max_distance = 1, smoothing_iterations = 2L)))

  expect_equal(unsmoothed[2, 2], 13 / 3, tolerance = 1e-6)
  expect_equal(smoothed1[2, 2], 109 / 27, tolerance = 1e-6)
  expect_equal(smoothed2[2, 2], 973 / 243, tolerance = 1e-6)
  expect_false(isTRUE(all.equal(smoothed1[2, 2], unsmoothed[2, 2], tolerance = 1e-3)))
  expect_identical(smoothed1[-5L], m[-5L])
  expect_identical(smoothed2[-5L], m[-5L])
  expect_false(anyNA(smoothed1))
  expect_false(anyNA(smoothed2))
})

test_that("tr_fill_nodata supports logical/numeric/raster/multi-band masks and self-masking", {
  a <- matrix(c(1, -9999, 3, 4, 5, 6), nrow = 2, ncol = 3, byrow = TRUE)
  src <- tr_raster(a, ext = c(xmin = 0, ymin = 0, xmax = 3, ymax = 2), crs = "EPSG:3857", nodata = -9999, datatype = "int16")

  # Logical matrix mask (TRUE = valid donor, FALSE/NA = hole).
  lgl_mask <- matrix(c(TRUE, FALSE, TRUE, TRUE, TRUE, TRUE), nrow = 2, ncol = 3, byrow = TRUE)
  out_lgl <- tr_fill_nodata(src, mask = lgl_mask, max_distance = 1)
  if (requireNamespace("jsonlite", quietly = TRUE)) {
    expect_identical(tr_info(out_lgl)$bands$data_type, "Int16")
  }
  expect_identical(unname(as.matrix(out_lgl))[1, 2], 3)

  # Numeric matrix with NA (NA -> 0 hole).
  num_mask <- matrix(c(1, NA, 1, 1, 1, 1), nrow = 2, ncol = 3, byrow = TRUE)
  expect_identical(unname(as.matrix(tr_fill_nodata(src, mask = num_mask, max_distance = 1))), unname(as.matrix(out_lgl)))

  # Multi-band lazy mask uses band 1 only.
  mask_tif <- tempfile(fileext = ".tif")
  on.exit(unlink(mask_tif), add = TRUE)
  mask_arr <- array(c(ifelse(lgl_mask, 255, 0), matrix(0, 2, 3)), dim = c(2L, 3L, 2L))
  tr_write(tr_raster(mask_arr, ext = c(xmin = 0, ymin = 0, xmax = 3, ymax = 2), datatype = "uint8"), mask_tif)
  expect_identical(unname(as.matrix(tr_fill_nodata(src, mask = mask_tif, max_distance = 1))), unname(as.matrix(out_lgl)))

  # Self-masking must not deadlock on Mutex locks (both eager and lazy handles).
  r_uint8 <- tr_raster(matrix(c(1, 0, 3), 1, 3), ext = c(xmin = 0, ymin = 0, xmax = 3, ymax = 1), datatype = "uint8")
  expect_identical(unname(as.matrix(tr_fill_nodata(r_uint8, mask = r_uint8))), matrix(c(1, 2, 3), 1, 3))
  self_tif <- tempfile(fileext = ".tif")
  on.exit(unlink(self_tif), add = TRUE)
  tr_write(r_uint8, self_tif)
  lazy_uint8 <- tr_raster(self_tif)
  expect_identical(unname(as.matrix(tr_fill_nodata(lazy_uint8, mask = lazy_uint8))), matrix(c(1, 2, 3), 1, 3))

  expect_error(tr_fill_nodata(src, mask = lgl_mask[, -1, drop = FALSE]), "size")
})

test_that("tr_fill_nodata uses sidecar .msk by default and keeps scale/offset/unit", {
  tif <- tempfile(fileext = ".tif")
  msk <- tempfile(fileext = ".tif")
  vrt <- tempfile(fileext = ".vrt")
  on.exit(unlink(c(tif, paste0(tif, ".msk"), msk, vrt)), add = TRUE)

  vals <- matrix(c(10, 990, 30), 1, 3)
  tr_write(tr_raster(vals, ext = c(xmin = 0, ymin = 0, xmax = 3, ymax = 1), crs = "EPSG:32631", datatype = "int16"), tif)
  tr_write(tr_raster(matrix(c(255, 0, 255), 1, 3), ext = c(xmin = 0, ymin = 0, xmax = 3, ymax = 1), datatype = "uint8"), msk)
  file.rename(msk, paste0(tif, ".msk"))

  expect_equal(unname(as.matrix(tr_fill_nodata(tif))), matrix(c(10, 20, 30), 1, 3))
  expect_equal(unname(as.matrix(tr_fill_nodata(tr_raster(tif, lazy = FALSE)))), matrix(c(10, 20, 30), 1, 3))
  # Overwriting `tif` clears its stale .msk sidecar so reopened values match in-memory fill.
  tif_ow <- tempfile(fileext = ".tif")
  msk_ow <- tempfile(fileext = ".tif")
  on.exit(unlink(c(tif_ow, paste0(tif_ow, ".msk"), msk_ow)), add = TRUE)
  tr_write(tr_raster(vals, ext = c(xmin = 0, ymin = 0, xmax = 3, ymax = 1), crs = "EPSG:32631", datatype = "int16"), tif_ow)
  tr_write(tr_raster(matrix(c(255, 0, 255), 1, 3), ext = c(xmin = 0, ymin = 0, xmax = 3, ymax = 1), datatype = "uint8"), msk_ow)
  file.rename(msk_ow, paste0(tif_ow, ".msk"))
  out_ow <- tr_fill_nodata(tif_ow, dst = tif_ow, overwrite = TRUE)
  expect_equal(unname(as.matrix(out_ow)), matrix(c(10, 20, 30), 1, 3))
  expect_equal(unname(as.matrix(tr_raster(tif_ow))), matrix(c(10, 20, 30), 1, 3))

  # Retained input mask at `<dst>.msk` stays untouched on disk and does not hide filled cells.
  src_keep <- tr_raster(vals, ext = c(xmin = 0, ymin = 0, xmax = 3, ymax = 1), crs = "EPSG:32631", datatype = "int16")
  dst_keep <- tempfile(fileext = ".tif")
  msk_keep <- paste0(dst_keep, ".msk")
  asc_dst <- tempfile(fileext = ".asc")
  asc_msk <- paste0(asc_dst, ".msk")
  on.exit(unlink(c(dst_keep, msk_keep, asc_dst, asc_msk)), add = TRUE)
  tr_write(tr_raster(matrix(c(255, 0, 255), 1, 3), ext = c(xmin = 0, ymin = 0, xmax = 3, ymax = 1), datatype = "uint8"), msk_keep, driver = "GTiff")
  expected_keep <- unname(as.matrix(tr_fill_nodata(src_keep, mask = msk_keep)))

  out_keep_new <- tr_fill_nodata(src_keep, dst = dst_keep, mask = msk_keep)
  expect_true(file.exists(msk_keep))
  expect_identical(unname(as.matrix(tr_raster(msk_keep))), matrix(c(255, 0, 255), 1, 3))
  expect_equal(unname(as.matrix(out_keep_new)), expected_keep)
  expect_equal(unname(as.matrix(tr_raster(dst_keep))), expected_keep)

  out_keep_ow <- tr_fill_nodata(src_keep, dst = dst_keep, mask = msk_keep, overwrite = TRUE)
  expect_true(file.exists(msk_keep))
  expect_identical(unname(as.matrix(tr_raster(msk_keep))), matrix(c(255, 0, 255), 1, 3))
  expect_equal(unname(as.matrix(out_keep_ow)), expected_keep)
  expect_equal(unname(as.matrix(tr_raster(dst_keep))), expected_keep)

  tr_write(tr_raster(matrix(c(255, 0, 255), 1, 3), ext = c(xmin = 0, ymin = 0, xmax = 3, ymax = 1), datatype = "uint8"), asc_msk, driver = "GTiff")
  expect_error(tr_fill_nodata(src_keep, dst = asc_dst, mask = asc_msk), "retained .*\\.msk")
  expect_true(file.exists(asc_msk))
  # Explicit mask overrides the sidecar .msk.
  expect_equal(unname(as.matrix(tr_fill_nodata(tif, mask = matrix(1, 1, 3)))), vals)

  writeLines(sprintf(
    '<VRTDataset rasterXSize="3" rasterYSize="1"><GeoTransform>0, 1, 0, 1, 0, -1</GeoTransform>
      <VRTRasterBand dataType="Int16" band="1"><Description>t2m</Description><UnitType>K</UnitType>
      <NoDataValue>990</NoDataValue><Offset>5</Offset><Scale>0.1</Scale>
      <SimpleSource><SourceFilename>%s</SourceFilename><SourceBand>1</SourceBand></SimpleSource>
      </VRTRasterBand></VRTDataset>', tif), vrt)
  out_vrt <- tr_fill_nodata(vrt)
  expect_identical(names(out_vrt), "t2m")
  if (requireNamespace("jsonlite", quietly = TRUE)) {
    expect_identical(tr_info(out_vrt)$bands$unit, "K")
  }
  expect_equal(unname(as.matrix(out_vrt)), matrix(c(10, 20, 30) * 0.1 + 5, 1, 3))
})

test_that("tr_fill_nodata handles dst, overwrite, creation options, and VRT refusal", {
  src <- tr_raster(matrix(c(0, 1, 2, 3, -9999, 5, 6, 7, 8), 3, 3, byrow = TRUE),
                   ext = c(xmin = 0, ymin = 0, xmax = 3, ymax = 3), crs = "EPSG:32610", nodata = -9999, datatype = "int16")
  dst <- tempfile(fileext = ".tif")
  vrt <- tempfile(fileext = ".vrt")
  on.exit(unlink(c(dst, vrt)), add = TRUE)

  out <- tr_fill_nodata(src, dst = dst, max_distance = 1, compress = "DEFLATE", tile_size = 16, options = c(PREDICTOR = "2"))
  expect_true(file.exists(dst))
  expect_equal(unname(as.matrix(out))[2, 2], 4)
  expect_error(tr_fill_nodata(src, dst = dst), "already exists")
  out2 <- tr_fill_nodata(src, dst = dst, interpolation = "nearest", overwrite = TRUE)
  expect_equal(unname(as.matrix(out2))[2, 2], 1)

  expect_error(tr_fill_nodata(src, compress = "DEFLATE"), "when `dst` is given")
  expect_error(tr_fill_nodata(src, format = "GTiff"), "when `dst` is given")
  expect_error(tr_fill_nodata(src, tile_size = 16), "when `dst` is given")
  expect_error(tr_fill_nodata(src, bigtiff = TRUE), "when `dst` is given")
  expect_error(tr_fill_nodata(src, options = c(COMPRESS = "DEFLATE")), "when `dst` is given")
  expect_error(tr_fill_nodata(src, dst = vrt), "VRT")
  expect_error(tr_fill_nodata(src, dst = tempfile(fileext = ".tif"), format = "VRT"), "VRT")
})

test_that("tr_fill_nodata refuses complex rasters and invalid arguments", {
  r <- tr_raster(matrix(c(1, NA, 3), 1, 3))
  expect_error(tr_fill_nodata(r, 2), "non-empty file path")
  expect_error(tr_fill_nodata(r, band = 0), "1-based integer")
  expect_error(tr_fill_nodata(r, band = NA), "1-based integer")
  expect_error(tr_fill_nodata(r, max_distance = -1), "non-negative finite")
  expect_error(tr_fill_nodata(r, max_distance = Inf), "non-negative finite")
  expect_error(tr_fill_nodata(r, interpolation = "linear"), "inv_dist")
  expect_error(tr_fill_nodata(r, smoothing_iterations = -1), "non-negative integer")
  expect_error(tr_fill_nodata(r, bigtiff = 1), "`TRUE` or `FALSE`")
  expect_error(tr_fill_nodata(r, overwrite = NA), "`TRUE` or `FALSE`")

  # Complex64 TIFF must be rejected both lazy and eager.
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
    expect_error(tr_fill_nodata(tr_raster(cplx, lazy = lazy)), "real-valued")
  }
})
