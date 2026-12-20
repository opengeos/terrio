# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

test_that("tr_to_bytes() and tr_open_bytes() round-trip GeoTIFF and COG rasters", {
  m <- matrix(as.double(1:64), 8, 8, byrow = TRUE)
  r <- tr_raster(m, ext = c(xmin = 0, ymin = 0, xmax = 8, ymax = 8), crs = "EPSG:4326", names = "elev")

  tif_bytes <- tr_to_bytes(r, "test.tif")
  expect_type(tif_bytes, "raw")
  expect_gt(length(tif_bytes), 0L)

  r_eager <- tr_open_bytes(tif_bytes, "test.tif", lazy = FALSE)
  expect_s3_class(r_eager, "terrio_rast")
  expect_identical(dim(r_eager), c(8L, 8L, 1L))
  expect_equal(as.numeric(tr_read(r_eager)), as.numeric(tr_read(r)))

  r_lazy <- tr_open_bytes(tif_bytes, "test.tif", lazy = TRUE)
  expect_identical(names(r_lazy), "elev")
  expect_equal(as.numeric(tr_read(tr_read_window(r_lazy, 2L, 2L, 3L, 3L))),
               as.numeric(tr_read(r)[2:4, 2:4, 1L]))

  rds_file <- tempfile(fileext = ".rds")
  on.exit(unlink(rds_file), add = TRUE)
  saveRDS(r_lazy, rds_file)
  r_rehydrated <- readRDS(rds_file)
  expect_equal(as.numeric(tr_read(r_rehydrated)), as.numeric(tr_read(r)))

  r_big <- tr_raster(matrix(as.double(seq_len(256 * 256)), 256, 256, byrow = TRUE),
                     ext = c(xmin = 0, ymin = 0, xmax = 256, ymax = 256), crs = "EPSG:4326")
  cog_bytes <- tr_to_bytes(r_big, "cog.tif", cog = TRUE, tile_size = 128L, overviews = c(2L))
  r_cog <- tr_open_bytes(cog_bytes, "cog.tif", lazy = TRUE)
  expect_true(nrow(tr_overviews(r_cog)) >= 1L)
})

test_that("tr_to_bytes() and tr_open_bytes() round-trip vector formats including multi-layer GPKG and zipped Shapefile", {
  pts <- tr_vector(data.frame(x = c(-99.1, -98.5), y = c(19.4, 20.1), name = c("a", "b")), crs = "EPSG:4326")

  for (ext in c("pts.geojson", "pts.fgb", "pts.gpkg", "pts.shp.zip")) {
    buf <- tr_to_bytes(pts, ext)
    expect_type(buf, "raw")
    expect_gt(length(buf), 0L)
    back <- tr_open_bytes(buf, ext)
    expect_s3_class(back, "terrio_vect")
    expect_identical(dim(back), c(2L, 1L))
    expect_identical(sort(as.data.frame(back)$name), c("a", "b"))
  }

  gpkg_all <- tr_to_bytes(pts, "all.gpkg", all_layers = TRUE)
  expect_identical(dim(tr_open_bytes(gpkg_all, "all.gpkg")), c(2L, 1L))

  expect_error(tr_open_bytes(tr_to_bytes(pts, "pts.geojson"), "pts.geojson", lazy = TRUE))
  expect_error(tr_to_bytes(pts, "pts.gpkg", creation_options = c(NO_SUCH_OPT = "1")))
})

test_that("tr_validate_cog() validates COG paths and raw bytes under rio-cogeo and gdal profiles", {
  m <- matrix(as.double(seq_len(600 * 600)), 600, 600, byrow = TRUE)
  r <- tr_raster(m, ext = c(xmin = 0, ymin = 0, xmax = 600, ymax = 600), crs = "EPSG:4326")

  tf_cog <- tempfile(fileext = ".tif")
  tf_strip <- tempfile(fileext = ".tif")
  on.exit(unlink(c(tf_cog, tf_strip)), add = TRUE)

  tr_write(r, tf_cog, cog = TRUE, tile_size = 256L, overviews = c(2L))
  tr_write(r, tf_strip, driver = "GTiff")

  res_cog <- tr_validate_cog(tf_cog)
  expect_true(res_cog$is_valid)
  expect_identical(res_cog$errors, character(0))

  cog_bytes <- tr_to_bytes(r, "valid.tif", cog = TRUE, tile_size = 256L, overviews = c(2L))
  expect_true(tr_validate_cog(cog_bytes)$is_valid)
  expect_true(tr_validate_cog(cog_bytes, profile = "gdal", full_check = TRUE)$is_valid)
  expect_true(tr_validate_cog(cog_bytes, profile = "gdal", full_check = FALSE)$is_valid)

  res_strip <- tr_validate_cog(tf_strip)
  expect_false(res_strip$is_valid)
  expect_gt(length(res_strip$errors), 0L)

  tiled_no_ovr <- tr_to_bytes(
    r,
    "tiled_no_ovr.tif",
    driver = "GTiff",
    creation_options = c(TILED = "YES", BLOCKXSIZE = "256", BLOCKYSIZE = "256")
  )
  res_loose <- tr_validate_cog(tiled_no_ovr, strict = FALSE)
  expect_true(res_loose$is_valid)
  expect_gt(length(res_loose$warnings), 0L)
  res_strict <- tr_validate_cog(tiled_no_ovr, strict = TRUE)
  expect_false(res_strict$is_valid)

  expect_error(tr_validate_cog(r), "not a `terrio_rast`")
})
