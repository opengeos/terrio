# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

# A plane on pixels twice as wide as high, with a hole of 2 x 3 pixels and a missing corner.
plane <- outer(1:7, 1:8, function(i, j) 100 + 3 * i - 2 * j)
holed <- plane
holed[3:4, 4:6] <- NA
holed[1, 1] <- NA
wide <- c(xmin = 500000, ymin = 4000000, xmax = 500160, ymax = 4000070)

test_that("tr_interpolate_na fills a plane exactly inside the hull of the valid pixels", {
  r <- tr_raster(holed, ext = wide, crs = "EPSG:32631", names = "elev")
  inside <- plane
  inside[1, 1] <- NA
  for (method in c("linear", "cubic")) {
    out <- tr_interpolate_na(r, method)
    expect_equal(unname(as.matrix(out)), inside, tolerance = 1e-6)
    expect_identical(tr_info(out)$bands$data_type, "Float64")
  }
  expect_identical(names(out), "elev")
  expect_identical(unclass(tr_bounds(out)), unclass(tr_bounds(r)))
  expect_identical(tr_crs(out)$epsg, 32631L)
  # The source is left as it is.
  expect_identical(unname(as.matrix(r)), holed)
})

test_that("tr_interpolate_na takes the nearest pixel in map units, and keeps the type", {
  r <- tr_raster(holed, ext = wide, crs = "EPSG:32631", datatype = "int16")
  out <- tr_interpolate_na(r)
  # Rows are nearer than columns: the hole takes the rows above and below it.
  nearest <- plane
  nearest[3, 4:6] <- plane[2, 4:6]
  nearest[4, 4:6] <- plane[5, 4:6]
  nearest[1, 1] <- plane[2, 1]
  expect_identical(unname(as.matrix(out)), nearest)
  expect_identical(tr_info(out)$bands$data_type, "Int16")
})

test_that("tr_interpolate_na fills the chosen band of lazy and eager rasters alike", {
  path <- tempfile(fileext = ".tif")
  on.exit(unlink(path))
  tr_write(tr_raster(array(c(plane * 0, holed), c(7, 8, 2)), ext = wide, crs = "EPSG:32631", names = c("zero", "elev")), path)
  expected <- tr_read(tr_interpolate_na(tr_raster(holed, ext = wide), "linear"))
  for (x in list(path, tr_raster(path), tr_raster(path, lazy = FALSE))) {
    out <- tr_interpolate_na(x, "linear", band = 2)
    expect_identical(dim(out), c(7L, 8L, 1L))
    expect_equal(c(tr_read(out)), c(expected))
    expect_identical(names(out), "elev")
  }
  expect_error(tr_interpolate_na(path, band = 3), "band")
  expect_error(tr_interpolate_na(tr_raster(path, lazy = FALSE), band = 3), "band")
})

test_that("tr_interpolate_na uses a mask instead of the nodata value", {
  r <- tr_raster(holed, ext = wide, crs = "EPSG:32631", nodata = -9999)
  valid <- !is.na(holed)
  valid[6, 2:3] <- FALSE
  out <- as.matrix(tr_interpolate_na(r, "linear", mask = valid))
  expect_equal(out[-1, ], plane[-1, ], tolerance = 1e-9, ignore_attr = TRUE)
  expect_identical(as.matrix(tr_interpolate_na(r, "linear", mask = tr_raster(valid))), out)
  # `NA` in a mask is a pixel to fill.
  expect_identical(as.matrix(tr_interpolate_na(r, "linear", mask = ifelse(valid, 1, NA))), out)
  expect_identical(as.matrix(tr_interpolate_na(r, "linear", mask = ifelse(valid, TRUE, NA))), out)
  # The nodata pixels a mask says are valid are kept.
  expect_identical(unname(as.matrix(tr_interpolate_na(r, mask = matrix(1, 7, 8)))), holed)
  expect_error(tr_interpolate_na(r, mask = valid[-1, ]), "size")
})

test_that("tr_interpolate_na uses the mask of a file by default", {
  path <- tempfile(fileext = ".tif")
  on.exit(unlink(paste0(path, c("", ".msk"))))
  values <- plane
  values[3:4, 4:6] <- 0
  tr_write(tr_raster(values, ext = wide, crs = "EPSG:32631"), path)
  msk <- tempfile(fileext = ".tif")
  tr_write(tr_raster(ifelse(values == 0, 0, 255), ext = wide, datatype = "uint8"), msk)
  file.rename(msk, paste0(path, ".msk"))
  expect_equal(unname(as.matrix(tr_interpolate_na(path, "linear"))), plane, tolerance = 1e-9)
  expect_equal(unname(as.matrix(tr_interpolate_na(tr_raster(path, lazy = FALSE), "linear"))), plane, tolerance = 1e-9)
  # The file has no nodata value, so pixels outside the hull are unchanged.
  corner <- matrix(TRUE, nrow(values), ncol(values))
  corner[1, 1] <- FALSE
  expect_identical(unname(as.matrix(tr_interpolate_na(path, "linear", mask = corner))), values)
  # A mask given instead replaces the file's.
  expect_identical(unname(as.matrix(tr_interpolate_na(path, mask = matrix(1, 7, 8)))), values)
})

test_that("tr_interpolate_na fills NaN pixels on request", {
  path <- tempfile(fileext = ".asc")
  on.exit(unlink(path))
  writeLines(c(
    "ncols 4", "nrows 2", "xllcorner 0", "yllcorner 0", "cellsize 1", "NODATA_value -9999",
    "1.5 nan -9999 4.5", "5.5 6.5 7.5 8.5"
  ), path)
  # Without `nan_missing`, the NaN spreads to the nodata pixel it is the nearest to.
  kept <- matrix(c(1.5, NA, NA, 4.5, 5.5, 6.5, 7.5, 8.5), 2, byrow = TRUE)
  expect_equal(unname(as.matrix(tr_interpolate_na(path))), kept)
  # Of equally near pixels, the leftmost is taken.
  filled <- matrix(c(1.5, 1.5, 7.5, 4.5, 5.5, 6.5, 7.5, 8.5), 2, byrow = TRUE)
  expect_equal(unname(as.matrix(tr_interpolate_na(path, nan_missing = TRUE))), filled)
})

test_that("tr_interpolate_na keeps the scale and offset, so that the values stay in their unit", {
  path <- tempfile(fileext = ".tif")
  vrt <- tempfile(fileext = ".vrt")
  on.exit(unlink(c(path, vrt)))
  tr_write(tr_raster(holed, ext = wide, crs = "EPSG:32631", datatype = "int16", nodata = -99), path)
  writeLines(sprintf(
    '<VRTDataset rasterXSize="8" rasterYSize="7"><GeoTransform>500000, 20, 0, 4000070, 0, -10</GeoTransform>
      <VRTRasterBand dataType="Int16" band="1"><Description>t2m</Description><UnitType>K</UnitType>
      <NoDataValue>-99</NoDataValue><Offset>5</Offset><Scale>0.1</Scale>
      <SimpleSource><SourceFilename>%s</SourceFilename><SourceBand>1</SourceBand></SimpleSource>
      </VRTRasterBand></VRTDataset>', path), vrt)
  # The second band of a file read lazily, or opened whole.
  two <- tempfile(fileext = ".vrt")
  on.exit(unlink(two), add = TRUE)
  first <- sprintf('<VRTRasterBand dataType="Int16" band="1"><SimpleSource><SourceFilename>%s</SourceFilename><SourceBand>1</SourceBand></SimpleSource></VRTRasterBand>', path)
  text <- sub('<VRTRasterBand dataType="Int16" band="1"><Desc', paste0(first, '<VRTRasterBand dataType="Int16" band="2"><Desc'), readLines(vrt), fixed = TRUE)
  writeLines(text, two)
  tif <- tempfile(fileext = ".tif")
  on.exit(unlink(tif), add = TRUE)
  tr_write(tr_raster(two), tif)
  for (out in list(
    tr_interpolate_na(vrt, "linear"),
    tr_interpolate_na(tr_raster(tif), "linear", band = 2),
    tr_interpolate_na(tr_raster(tif, lazy = FALSE), "linear", band = 2)
  )) {
    expect_equal(unname(as.matrix(out))[-1, ], plane[-1, ] * 0.1 + 5)
    expect_equal(tr_read(out, unscale = FALSE)[-1, , 1], plane[-1, ])
    expect_identical(names(out), "t2m")
    expect_identical(tr_info(out)$bands$unit, "K")
  }
})

test_that("tr_interpolate_na refuses bad arguments", {
  r <- tr_raster(holed)
  expect_error(tr_interpolate_na(r, "quintic"), "should be one of")
  for (band in list(0, NA, 1.5, 1:2, "1")) {
    expect_error(tr_interpolate_na(r, band = band), "1-based integer")
  }
  expect_error(tr_interpolate_na(r, nan_missing = NA), "`TRUE` or `FALSE`")
})

test_that("tr_interpolate_na refuses complex rasters, lazy or eager", {
  path <- tempfile(fileext = ".tif")
  on.exit(unlink(path))
  # A 2 x 1 complex64 TIFF, which `tr_write()` cannot make.
  tags <- rbind(
    c(256, 3, 1, 2), c(257, 3, 1, 1), c(258, 3, 1, 64), c(259, 3, 1, 1), c(262, 3, 1, 1),
    c(273, 4, 1, 0), c(277, 3, 1, 1), c(278, 3, 1, 1), c(279, 4, 1, 16), c(339, 3, 1, 6)
  )
  # The pixels follow the 8 bytes of the header and the directory.
  tags[tags[, 1] == 273, 4] <- 8 + 2 + nrow(tags) * 12 + 4
  con <- file(path, "wb")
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
    expect_error(tr_interpolate_na(tr_raster(path, lazy = lazy)), "real-valued")
  }
})
