test_that("raster print is a class line followed by the core info text", {
  r <- tr_raster(matrix(as.double(1:15), nrow = 3, ncol = 5, byrow = TRUE),
                 ext = c(xmin = 0, ymin = 0, xmax = 5, ymax = 3), crs = "EPSG:4326")
  core <- terrio:::.rast_handle(r)$info_text()
  expect_identical(capture.output(print(r)), strsplit(paste0("<terrio_rast> in-memory\n", core), "\n")[[1]])
})

test_that("raster print gives size as width x height while dim is rows, cols, bands", {
  r <- tr_raster(matrix(as.double(1:15), nrow = 3, ncol = 5, byrow = TRUE),
                 ext = c(xmin = 0, ymin = 0, xmax = 5, ymax = 3), crs = "EPSG:4326")
  expect_identical(dim(r), c(3L, 5L, 1L))
  expect_match(paste(capture.output(print(r)), collapse = "\n"), "Size: 5 x 3, 1 band(s)", fixed = TRUE)
})

test_that("raster print shows band names as descriptions", {
  r <- tr_raster(array(as.double(1:8), dim = c(2, 2, 2)),
                 ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:4326",
                 names = c("red", "nir"))
  out <- paste(capture.output(print(r)), collapse = "\n")
  expect_match(out, "Description = red", fixed = TRUE)
  expect_match(out, "Description = nir", fixed = TRUE)
})

test_that("lazy GeoTIFF print names the lazy mode and driver", {
  tf <- tempfile(fileext = ".tif")
  on.exit(unlink(tf), add = TRUE)
  tr_write(tr_raster(matrix(as.double(1:6), nrow = 2),
                     ext = c(xmin = 0, ymin = 0, xmax = 3, ymax = 2), crs = "EPSG:4326"), tf)
  out <- capture.output(print(tr_raster(tf)))
  expect_identical(out[1L], "<terrio_rast> lazy")
  expect_true("Driver: GTiff" %in% out)
})

test_that("vector print names the active layer and feature count", {
  v <- tr_vector("POINT (1 2)", crs = "EPSG:4326")
  out <- capture.output(print(v))
  expect_match(out[1L], "^<terrio_vect> layer: ")
  expect_true(any(grepl("Features: 1", out, fixed = TRUE)))
})

test_that("raster print reports a missing CRS as unknown", {
  r <- tr_raster(matrix(as.double(1:4), 2, 2), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2))
  expect_true(tr_crs(r)$is_empty)
  expect_true("CRS: unknown" %in% capture.output(print(r)))
})
