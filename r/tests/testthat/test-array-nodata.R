# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

square <- function(v) matrix(v, 2, 2, byrow = TRUE)

declared <- function(r) tr_info(r)$bands$nodata

test_that("missing cells, `NA` or `NaN`, read back as `NA` in memory and from a file", {
  skip_if_not_installed("jsonlite")
  path <- tempfile(fileext = ".tif")
  on.exit(unlink(path))
  defaults <- list(float64 = "nan", float32 = "nan", uint8 = 255, int16 = -32768)
  for (dt in names(defaults)) {
    for (none in list(NULL, NA, NA_real_, NA_integer_)) {
      r <- expect_no_warning(tr_raster(square(c(NA, NaN, 1, 2)), datatype = dt, nodata = none, names = "elev"))
      tr_write(r, path, overwrite = TRUE)
      for (x in list(r, tr_raster(path), tr_raster(path, lazy = FALSE))) {
        expect_identical(unname(as.matrix(x)), square(c(NA, NA, 1, 2)))
        expect_equal(declared(x), defaults[[dt]])
      }
    }
  }
  expect_identical(names(r), "elev")
  expect_true(tr_crs(r)$is_empty)
})

test_that("a raster without missing cells has no nodata value by default", {
  skip_if_not_installed("jsonlite")
  for (none in list(NULL, NA)) {
    r <- expect_no_warning(tr_raster(square(c(-9999, 255, 1, 2)), nodata = none))
    expect_identical(declared(r), NA)
    expect_identical(unname(as.matrix(r)), square(c(-9999, 255, 1, 2)))
  }
  expect_identical(declared(tr_raster(square(1:4), nodata = NaN)), "nan")
  f <- tempfile(fileext = ".tif")
  tr_write(tr_raster(square(1:4)), f)
  expect_identical(dim(tr_raster(f, nodata = NA)), dim(tr_raster(f)))
})

test_that("the default nodata value of an integer type is not one of the cells", {
  expect_error(tr_raster(square(c(NA, 255, 2, 3)), datatype = "uint8"), "valid value 255")
  r <- tr_raster(square(c(NA, 255, 2, 3)), datatype = "uint8", nodata = 0)
  expect_identical(unname(as.matrix(r)), square(c(NA, 255, 2, 3)))
})

test_that("a missing cell takes the nodata value and reads back as `NA`", {
  for (x in list(square(c(NA, 1, 2, 3)), square(c(NaN, 1, 2, 3)), square(c(NA, 1L, 2L, 3L)), square(c(NA, TRUE, FALSE, TRUE)))) {
    for (dt in c("float64", "float32", "uint8", "int16")) {
      r <- tr_raster(x, datatype = dt, nodata = 99)
      expect_identical(unname(as.matrix(r))[1, 1], NA_real_)
      expect_false(anyNA(as.matrix(r)[-1]))
    }
    expect_identical(unname(as.matrix(tr_raster(x, nodata = NaN)))[1, 1], NA_real_)
  }
})

test_that("an `NA` cell reads back with a nodata value that float32 rounds", {
  # The last is the lowest float32 as gdalinfo prints it.
  for (nodata in c(0.1, -9999.9, -3.4028235e38)) {
    r <- expect_no_warning(tr_raster(square(c(NA, 1, 2, 3)), datatype = "float32", nodata = nodata))
    expect_identical(unname(as.matrix(r)), square(c(NA, 1, 2, 3)))
    f <- tempfile(fileext = ".map")
    tr_write_raster(r, f)
    expect_identical(unname(as.matrix(tr_raster(f))), square(c(NA, 1, 2, 3)))
  }
})

test_that("a nodata value the type cannot hold warns and is not declared", {
  skip_if_not_installed("jsonlite")
  cases <- list(list("uint8", -9999), list("uint8", 1.5), list("uint8", NaN), list("float32", 1e40))
  for (case in cases) {
    dt <- case[[1]]
    nodata <- case[[2]]
    message <- sprintf("cannot be held by %s pixels", dt)
    expect_warning(r <- tr_raster(square(c(1, 2, 3, 4)), datatype = dt, nodata = nodata), message)
    expect_identical(declared(r), NA)
    expect_identical(unname(as.matrix(r)), square(c(1, 2, 3, 4)))
    expect_warning(
      expect_error(
        tr_raster(square(c(NA, 2, 3, 4)), datatype = dt, nodata = nodata),
        sprintf("'%s' cannot hold .* pass a value it holds", dt)
      ),
      message
    )
  }
})

test_that("a warning turned into an error is an ordinary R error and leaves none queued", {
  old <- options(warn = 2)
  on.exit(options(old))
  expect_error(tr_raster(square(c(1, 2, 3, 4)), datatype = "uint8", nodata = -9999), "cannot be held")
  expect_no_warning(tr_raster(square(c(1, 2, 3, 4)), datatype = "uint8", nodata = 9))
})

test_that("`nodata` is `NULL` or one number", {
  for (bad in list(c(1, 2), c(NA, 1), "5", TRUE, numeric(), list(1))) {
    expect_error(tr_raster(square(c(1, 2, 3, 4)), nodata = bad), "single number")
  }
})

test_that("a scaled window keeps `NA` cells", {
  path <- tempfile(fileext = ".tif")
  on.exit(unlink(c(path, paste0(path, ".aux.xml"))))
  tr_write(tr_raster(square(c(NA, 10, 20, 30)), datatype = "int16", nodata = -1), path)
  writeLines(
    "<PAMDataset><PAMRasterBand band=\"1\"><Scale>0.5</Scale></PAMRasterBand></PAMDataset>",
    paste0(path, ".aux.xml")
  )
  window <- tr_read_window(tr_raster(path), col = 1L, row = 1L, width = 2L, height = 2L)
  expect_identical(unname(as.matrix(window)), square(c(NA, 5, 10, 15)))
})
