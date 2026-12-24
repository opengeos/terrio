# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

test_that("integer rasters (uint8, uint16, int16) and float -9999 preserve exact NA semantics", {
  for (dt in c("uint8", "uint16", "int16")) {
    m <- matrix(c(0, NA, 10, 42), nrow = 2, ncol = 2, byrow = TRUE)
    r <- tr_raster(m, ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:4326", datatype = dt)
    out <- as.matrix(r)
    expect_equal(out[1, 1], 0)
    expect_true(is.na(out[1, 2]))
    expect_equal(out[2, 1], 10)
    expect_equal(out[2, 2], 42)
  }

  # Polygon masking on a uint8 raster without nodata fills outside pixels with 0 and declares
  # no nodata, as `gdalwarp -cutline -crop_to_cutline` does (GDAL 3.11.4)
  m_u8 <- matrix(0, nrow = 6, ncol = 6)
  m_u8[3:4, 3:4] <- 100
  r_u8 <- tr_raster(m_u8, ext = c(xmin = 0, ymin = 0, xmax = 6, ymax = 6), crs = "EPSG:4326", datatype = "uint8")
  tri <- tr_vector("POLYGON ((1 1, 5 1, 5 5, 1 1))", crs = "EPSG:4326")
  masked <- tr_clip(r_u8, tri, mask = TRUE)
  vals <- tr_read(masked)
  expect_false(anyNA(vals))
  expect_true(all(vals %in% c(0, 100)))
  expect_true(any(vals == 100))

  # Legitimate -9999 measurement in float64 raster is preserved when nodata is unset
  m_f <- matrix(c(-9999, NA, 1.5, 2.5), nrow = 2, ncol = 2, byrow = TRUE)
  r_f <- tr_raster(m_f, ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:4326")
  out_f <- as.matrix(r_f)
  expect_equal(out_f[1, 1], -9999)
  expect_true(is.na(out_f[1, 2]))
})

test_that("copy-on-modify semantics hold for names<- and tr_assign_crs()", {
  r1 <- tr_raster(matrix(1:9, 3, 3), ext = c(xmin = 0, ymin = 0, xmax = 3, ymax = 3), crs = "EPSG:4326", names = "orig")
  r2 <- r1
  names(r2) <- "modified"
  r2 <- tr_assign_crs(r2, "EPSG:3857")

  expect_identical(names(r1), "orig")
  expect_identical(names(r2), "modified")
  expect_identical(tr_crs(r1)$epsg, 4326L)
  expect_identical(tr_crs(r2)$epsg, 3857L)


})

test_that("0-feature vectors work", {
  pts_na <- tr_vector(
    data.frame(x = c(0.5, NA, 3.5), y = c(3.5, NA, 0.5), id = 1:3),
    crs = "EPSG:4326"
  )
  v_empty <- pts_na[integer(0)]
  expect_identical(dim(v_empty), c(0L, 1L))
  expect_identical(nrow(as.data.frame(v_empty)), 0L)
  expect_identical(nrow(as.data.frame(v_empty, geometry = "wkt")), 0L)
})

test_that("tr_drivers lists readable or writable drivers", {
  drv <- tr_drivers()
  expect_true(all(drv$read | drv$write))
})

test_that("SpatRaster disk band-subset bridge preserves selected band only", {
  skip_if_not_installed("terra")

  tf <- tempfile(fileext = ".tif")
  on.exit(unlink(tf), add = TRUE)
  r2b <- tr_raster(array(as.double(1:32), dim = c(4, 4, 2)),
                 ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:4326", names = c("a", "b"))
  tr_write(r2b, tf)
  sr_b2 <- terra::rast(tf)[[2L]]
  back_b2 <- as_terrio(sr_b2)
  expect_identical(dim(back_b2), c(4L, 4L, 1L))
  expect_identical(names(back_b2), "b")
})

test_that("zonal mean/sd, masks, overrides, filters and input validation hold", {
  # 1. Exact tr_zonal mean & population standard deviation on bottom-left 2x2 cells:
  # Grid rows (top-down): [1,2,3,4], [5,6,7,8], [9,10,11,12], [13,14,15,16]
  # Polygon [0,2] x [0,2] covers bottom-left 2x2 cells c(9, 10, 13, 14):
  # Exact mean = 11.5; exact population sd = sqrt(((9-11.5)^2 + (10-11.5)^2 + (13-11.5)^2 + (14-11.5)^2) / 4) = sqrt(4.25)
  r <- tr_raster(matrix(as.double(1:16), 4, 4, byrow = TRUE), ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:4326")
  poly <- tr_vector("POLYGON ((0 0, 2 0, 2 2, 0 2, 0 0))", crs = "EPSG:4326")
  expected_cells <- c(9.0, 10.0, 13.0, 14.0)
  expected_mean <- mean(expected_cells)
  expected_pop_sd <- sqrt(mean((expected_cells - expected_mean)^2))

  z_unw <- as.data.frame(tr_zonal_stats(poly, r, stats = c("mean", "stddev")))
  expect_equal(z_unw$raster1_b1_mean, expected_mean, tolerance = 1e-6)
  expect_equal(z_unw$raster1_b1_stddev, expected_pop_sd, tolerance = 1e-6)

  z_area <- as.data.frame(tr_zonal_stats(poly, r, stats = c("mean", "stddev"), fractional = TRUE))
  expect_equal(z_area$raster1_b1_mean, expected_mean, tolerance = 1e-6)
  expect_equal(z_area$raster1_b1_stddev, expected_pop_sd, tolerance = 1e-6)

  w_rast <- tr_raster(matrix(2.0, 4, 4), ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:4326")
  z_wr <- as.data.frame(tr_zonal_stats(poly, r, stats = c("weighted_mean", "weighted_stddev"), fractional = TRUE, weights = w_rast))
  expect_equal(z_wr$raster1_b1_weighted_mean, expected_mean, tolerance = 1e-6)
  expect_equal(z_wr$raster1_b1_weighted_stddev, expected_pop_sd, tolerance = 1e-6)

  # 4. tr_transform_points preserves leading non-coordinate columns in data.frame
  df_in <- data.frame(id = 7L, x = -99.1332, y = 19.4326, tag = "cdmx", stringsAsFactors = FALSE)
  df_prj <- tr_transform_points(df_in, src_crs = "EPSG:4326", dst_crs = "EPSG:3857")
  expect_identical(df_prj$id, 7L)
  expect_identical(df_prj$tag, "cdmx")
  expect_equal(df_prj$x, -11035458.5008, tolerance = 1e-2)

  # 5. Masked crop on a uint8 raster without nodata keeps interior values and fills outside cells
  #    with 0, as `gdalwarp -cutline -crop_to_cutline` does (GDAL 3.11.4)
  m_u8 <- matrix(c(255, 255, 10, 10), nrow = 2, ncol = 2, byrow = TRUE)
  r_u8 <- tr_raster(m_u8, ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:4326", datatype = "uint8")
  l_poly <- tr_vector("POLYGON ((0 0, 1 0, 1 1, 2 1, 2 2, 0 2, 0 0))", crs = "EPSG:4326")
  mat_masked <- as.matrix(tr_clip(r_u8, l_poly, mask = TRUE))
  expect_equal(mat_masked[1, 1], 255)
  expect_equal(mat_masked[2, 1], 10)
  expect_equal(mat_masked[2, 2], 0)

  # 6. Singleton 1-row as.matrix(), empty band rejection, and lazy CRS override keeping overviews
  r_1row <- tr_raster(matrix(as.double(1:3), nrow = 1, ncol = 3), crs = "EPSG:4326")
  expect_identical(dim(as.matrix(r_1row)), c(1L, 3L))
  expect_error(r_1row[integer(0)], "non-empty")

  tf_cog <- tempfile(fileext = ".tif")
  on.exit(unlink(tf_cog), add = TRUE)
  r_big <- tr_raster(matrix(as.double(seq_len(128L * 128L)), 128L, 128L), ext = c(xmin = 0, ymin = 0, xmax = 128, ymax = 128), crs = "EPSG:4326")
  tr_write(r_big, tf_cog, cog = TRUE, tile_size = 64L, overviews = 2L)
  r_lazy <- tr_raster(tf_cog)
  expect_gte(nrow(tr_overviews(r_lazy)), 1L)
  r_lazy <- tr_assign_crs(r_lazy, "EPSG:3857")
  names(r_lazy) <- "elev_renamed"
  w_ov0 <- tr_read_window(r_lazy, 1L, 1L, 16L, 16L, overview = 0L)
  expect_identical(dim(w_ov0), c(16L, 16L, 1L))
  expect_identical(names(w_ov0), "elev_renamed")
  expect_identical(tr_crs(w_ov0)$epsg, 3857L)
  expect_identical(tr_info(r_lazy, stats = FALSE)$bands$description, "elev_renamed")
  # Warps keep band descriptions, as gdalwarp does.
  expect_identical(names(tr_warp(r_lazy, "EPSG:4326")), "elev_renamed")

  # 7. GeoJSON `ext = c(xmin, xmax, ymin, ymax)` + skip/max_features filtering and RDS persistence
  gj <- '{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"id":1},"geometry":{"type":"Point","coordinates":[0,0]}},{"type":"Feature","properties":{"id":2},"geometry":{"type":"Point","coordinates":[0.5,0.5]}},{"type":"Feature","properties":{"id":3},"geometry":{"type":"Point","coordinates":[10,10]}}]}'
  tf_gj <- tempfile(fileext = ".geojson")
  on.exit(unlink(tf_gj), add = TRUE)
  writeLines(gj, tf_gj)
  v_gj <- tr_vector(tf_gj, ext = c(xmin = -1, ymin = -1, xmax = 1, ymax = 1), skip = 1L, max_features = 1L)
  expect_identical(nrow(v_gj), 1L)
  expect_equal(as.data.frame(v_gj)$id, 2)

  tf_rds <- tempfile(fileext = ".rds")
  on.exit(unlink(tf_rds), add = TRUE)
  saveRDS(v_gj, tf_rds)
  v_gj_rds <- readRDS(tf_rds)
  expect_identical(nrow(v_gj_rds), 1L)
  expect_equal(as.data.frame(v_gj_rds)$id, 2)

  # as.data.frame(..., geometry = "wkt") does not clobber an existing "geometry" attribute column
  v_gattr <- tr_vector("POINT (1 2)", attrs = data.frame(geometry = "attr_label", stringsAsFactors = FALSE), crs = "EPSG:4326")
  df_gattr <- as.data.frame(v_gattr, geometry = "wkt")
  expect_identical(df_gattr$geometry, "attr_label")
  expect_match(df_gattr$wkt_geometry, "^POINT")

  # 8. Input validation: nodata bounds
  expect_warning(
    expect_error(tr_raster(matrix(c(NA_real_, 1), 1, 2), datatype = "uint8", nodata = 1e-10), "cannot hold"),
    "cannot be held by uint8"
  )
  expect_warning(
    expect_error(tr_raster(matrix(c(NA_real_, 1), 1, 2), datatype = "float32", nodata = 1e40), "cannot hold"),
    "cannot be held by float32"
  )
  expect_error(tr_raster(matrix(c(2^64, 1), 1, 2), datatype = "uint64"), "outside the representable range")
  expect_error(tr_raster(matrix(c(1e300, 1), 1, 2), datatype = "float32"), "finite range of 'float32'")

  # 9. Overwriting a raster removes stale .aux.xml sidecar
  tf_pam <- tempfile(fileext = ".tif")
  on.exit(unlink(c(tf_pam, paste0(tf_pam, ".aux.xml"))), add = TRUE)
  tr_write(tr_raster(matrix(7, 1, 1), nodata = 7), tf_pam)
  writeLines("<PAMDataset><PAMRasterBand band=\"1\"><NoDataValue>7</NoDataValue></PAMRasterBand></PAMDataset>", paste0(tf_pam, ".aux.xml"))
  tr_write(tr_raster(matrix(7, 1, 1)), tf_pam, overwrite = TRUE)
  expect_false(file.exists(paste0(tf_pam, ".aux.xml")))
  expect_equal(as.numeric(tr_read(tr_raster(tf_pam))), 7)

  # 10. Large 64-bit integers beyond 2^53 are preserved losslessly as character rather than rounded
  tf_i64 <- tempfile(fileext = ".geojson")
  on.exit(unlink(tf_i64), add = TRUE)
  writeLines(
    '{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"id":9007199254740993},"geometry":{"type":"Point","coordinates":[0,0]}}]}',
    tf_i64
  )
  id_col <- as.data.frame(tr_vector(tf_i64))$id
  if (requireNamespace("bit64", quietly = TRUE)) {
    expect_s3_class(id_col, "integer64")
    expect_identical(as.character(id_col), "9007199254740993")
  } else {
    expect_identical(id_col, "9007199254740993")
  }

  # 11. Scalar/NULL guards on crs and tr_dem scale
  expect_s3_class(tr_raster(matrix(1:4, 2, 2), crs = NULL), "terrio_rast")
  expect_error(tr_dem(r_1row, "slope", scale = c(1, 2)), "single numeric")

  # 12. Zero-width matrix extent rejected; eager raster stays eager after readRDS()
  expect_error(tr_raster(matrix(1:4, 2, 2), ext = c(xmin = 0, ymin = 0, xmax = 0, ymax = 2)), "positive width")
  r_eager_rds <- tr_raster(tf_pam, lazy = FALSE)
  tf_eager_rds <- tempfile(fileext = ".rds")
  on.exit(unlink(tf_eager_rds), add = TRUE)
  saveRDS(r_eager_rds, tf_eager_rds)
  r_eager_back <- readRDS(tf_eager_rds)
  expect_match(paste(capture.output(print(r_eager_back)), collapse = "\n"), "in-memory")
  # Renaming bands keeps an eager raster eager across readRDS()
  r_eager_named <- r_eager_rds
  names(r_eager_named) <- paste0("b", seq_len(dim(r_eager_named)[3L]))
  saveRDS(r_eager_named, tf_eager_rds)
  r_named_back <- readRDS(tf_eager_rds)
  expect_match(paste(capture.output(print(r_named_back)), collapse = "\n"), "in-memory")
  expect_identical(names(r_named_back), names(r_eager_named))
})

test_that("per-layer vector CRS overrides survive layer switching and readRDS()", {
  skip_if_not_installed("sf")

  tf <- tempfile(fileext = ".gpkg")
  on.exit(unlink(tf), add = TRUE)
  layer_a <- sf::st_sf(id = 1L, geometry = sf::st_sfc(sf::st_point(c(0, 0)), crs = 4326))
  layer_b <- sf::st_sf(id = 2L, geometry = sf::st_sfc(sf::st_point(c(1, 1)), crs = 3857))
  sf::st_write(layer_a, tf, layer = "layer_a", quiet = TRUE)
  sf::st_write(layer_b, tf, layer = "layer_b", quiet = TRUE)

  v <- tr_vector(tf)
  expect_identical(tr_list_layers(v), c("layer_a", "layer_b"))
  expect_identical(tr_crs(v)$epsg, 4326L)
  v <- tr_assign_crs(v, "EPSG:32615")
  expect_identical(tr_crs(v)$epsg, 32615L)

  vb <- tr_vector(v, layer = "layer_b")
  expect_identical(tr_crs(vb)$epsg, 3857L)

  tf_rds <- tempfile(fileext = ".rds")
  on.exit(unlink(tf_rds), add = TRUE)
  saveRDS(vb, tf_rds)
  vb_back <- readRDS(tf_rds)
  expect_identical(tr_crs(vb_back)$epsg, 3857L)

  va_back <- tr_vector(vb_back, layer = "layer_a")
  expect_identical(tr_crs(va_back)$epsg, 32615L)

  # Default active_layer ("") must still be restored after replaying overrides on another layer.
  v_default <- tr_vector(tf)
  v_default$crs_overrides <- list(layer_b = "EPSG:32615")
  saveRDS(v_default, tf_rds)
  v_default_back <- readRDS(tf_rds)
  expect_identical(tr_crs(v_default_back)$epsg, 4326L)
  expect_identical(as.data.frame(v_default_back)$id, 1L)
  expect_identical(tr_crs(tr_vector(v_default_back, layer = "layer_b"))$epsg, 32615L)

  # A legacy scalar override survives a layer switch and another round trip.
  v_legacy <- tr_vector(tf)
  v_legacy$crs_overrides <- NULL
  v_legacy$crs_override <- "EPSG:32615"
  saveRDS(v_legacy, tf_rds)
  vb_legacy <- tr_vector(readRDS(tf_rds), layer = "layer_b")
  saveRDS(vb_legacy, tf_rds)
  va_legacy <- tr_vector(readRDS(tf_rds), layer = "layer_a")
  expect_identical(tr_crs(va_legacy)$epsg, 32615L)

  # A legacy override set after switching with another case of the layer name.
  v_case <- tr_vector(tr_vector(tf), layer = "LAYER_B")
  v_case$crs_overrides <- NULL
  v_case$crs_override <- "EPSG:32616"
  saveRDS(v_case, tf_rds)
  v_case_back <- readRDS(tf_rds)
  expect_no_warning(expect_identical(tr_crs(v_case_back)$epsg, 32616L))

  # An override for a layer no longer in the source is dropped with a warning.
  v_stale <- tr_vector(tf)
  v_stale$crs_overrides <- list(gone = "EPSG:32615", layer_b = "EPSG:32616")
  saveRDS(v_stale, tf_rds)
  v_stale_back <- readRDS(tf_rds)
  expect_warning(dim(v_stale_back), "Layer 'gone' is no longer")
  expect_identical(tr_crs(v_stale_back)$epsg, 4326L)
  expect_identical(tr_crs(tr_vector(v_stale_back, layer = "layer_b"))$epsg, 32616L)
})

test_that("CRS overrides survive readRDS() for layers named with spaces or empty, and legacy objects", {
  tf_rds <- tempfile(fileext = ".rds")
  on.exit(unlink(tf_rds), add = TRUE)
  for (lyr in c(" points ", "")) {
    tf <- tempfile(fileext = ".geojson")
    writeLines(sprintf(
      '{"type":"FeatureCollection","name":"%s","features":[{"type":"Feature","properties":{"id":1},"geometry":{"type":"Point","coordinates":[1,2]}}]}',
      lyr
    ), tf)
    v <- tr_vector(tf)
    v <- tr_assign_crs(v, "EPSG:3857")
    saveRDS(v, tf_rds)
    v_back <- readRDS(tf_rds)
    expect_identical(tr_crs(v_back)$epsg, 3857L)
    expect_identical(as.data.frame(v_back)$id, 1L)
    unlink(tf)
  }

  # An object saved before overrides were kept per layer holds a scalar `crs_override`.
  tf <- tempfile(fileext = ".geojson")
  on.exit(unlink(tf), add = TRUE)
  writeLines('{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"id":1},"geometry":{"type":"Point","coordinates":[1,2]}}]}', tf)
  v_old <- tr_vector(tf)
  v_old$crs_overrides <- NULL
  v_old$crs_override <- "EPSG:3857"
  saveRDS(v_old, tf_rds)
  expect_identical(tr_crs(readRDS(tf_rds))$epsg, 3857L)
})

test_that("tr_assign_crs returns the object with the new CRS and leaves the original unchanged", {
  r <- tr_raster(matrix(1:4, 2, 2), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:4326")
  r2 <- tr_assign_crs(r, "EPSG:3857")
  expect_s3_class(r2, "terrio_rast")
  expect_identical(tr_crs(r2)$epsg, 3857L)
  expect_identical(tr_crs(r)$epsg, 4326L)
})

test_that("tr_bounds returns an object of class terrio_bounds", {
  r <- tr_raster(matrix(1:4, 2, 2), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:4326")
  expect_s3_class(tr_bounds(r), "terrio_bounds")
})

test_that("as.matrix rejects multiband rasters and as.data.frame gives one row per cell and one column per band", {
  arr <- array(as.double(1:24), dim = c(3, 4, 2))
  r <- tr_raster(arr, ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 3), crs = "EPSG:4326", names = c("b1", "b2"))
  expect_error(as.matrix(r))

  df <- as.data.frame(r)
  expect_identical(names(df), c("b1", "b2"))
  expect_identical(nrow(df), 12L)
  expect_equal(df$b1, as.vector(t(arr[, , 1])))
  expect_equal(df$b2, as.vector(t(arr[, , 2])))
  expect_equal(as.matrix(df), unname(terrio:::.read_cells(r)), ignore_attr = TRUE)

  skip_if_not_installed("terra")
  expect_equal(df, terra::values(as_terra(r), dataframe = TRUE), ignore_attr = TRUE)
})
