# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

test_that("integer rasters (uint8, uint16, int16) and float -9999 preserve exact NA semantics", {
  for (dt in c("uint8", "uint16", "int16")) {
    m <- matrix(c(0, NA, 10, 42), nrow = 2, ncol = 2, byrow = TRUE)
    r <- tr_rast(m, ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:4326", data_type = dt)
    out <- as.matrix(r, wide = TRUE)
    expect_equal(out[1, 1], 0)
    expect_true(is.na(out[1, 2]))
    expect_equal(out[2, 1], 10)
    expect_equal(out[2, 2], 42)
  }

  # Polygon masking on a uint8 raster without nodata fills outside pixels with 0 and declares
  # no nodata, as `gdalwarp -cutline -crop_to_cutline` does (GDAL 3.11.4)
  m_u8 <- matrix(0, nrow = 6, ncol = 6)
  m_u8[3:4, 3:4] <- 100
  r_u8 <- tr_rast(m_u8, ext = c(xmin = 0, ymin = 0, xmax = 6, ymax = 6), crs = "EPSG:4326", data_type = "uint8")
  tri <- tr_vect("POLYGON ((1 1, 5 1, 5 5, 1 1))", crs = "EPSG:4326")
  masked <- tr_crop(r_u8, tri, mask = TRUE)
  vals <- tr_values(masked)
  expect_false(anyNA(vals))
  expect_true(all(vals %in% c(0, 100)))
  expect_true(any(vals == 100))

  # Legitimate -9999 measurement in float64 raster is preserved when nodata is unset
  m_f <- matrix(c(-9999, NA, 1.5, 2.5), nrow = 2, ncol = 2, byrow = TRUE)
  r_f <- tr_rast(m_f, ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:4326")
  out_f <- as.matrix(r_f, wide = TRUE)
  expect_equal(out_f[1, 1], -9999)
  expect_true(is.na(out_f[1, 2]))
})

test_that("copy-on-modify semantics hold for names<-, tr_crs<-, and cube tr_slice/tr_isel/aperm", {
  r1 <- tr_rast(matrix(1:9, 3, 3), ext = c(xmin = 0, ymin = 0, xmax = 3, ymax = 3), crs = "EPSG:4326", names = "orig")
  r2 <- r1
  names(r2) <- "modified"
  tr_crs(r2) <- "EPSG:3857"

  expect_identical(names(r1), "orig")
  expect_identical(names(r2), "modified")
  expect_identical(tr_crs(r1)$epsg, 4326L)
  expect_identical(tr_crs(r2)$epsg, 3857L)

  arr <- array(as.double(1:60), dim = c(3, 4, 5))
  rc <- tr_rast(arr, ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 3), crs = "EPSG:4326")
  zdir <- tempfile(fileext = ".zarr")
  on.exit(unlink(zdir, recursive = TRUE), add = TRUE)
  tr_write(rc, zdir, driver = "Zarr")

  cb <- tr_cube(zdir)
  orig_shape <- dim(cb)
  s1 <- tr_slice(cb, 1L, start = 2L, count = 2L)
  s2 <- tr_isel(cb, 1L, index = 1L)
  s3 <- aperm(cb)

  expect_identical(dim(cb), orig_shape)
  expect_equal(dim(s1)[1L], 2L)
  expect_identical(length(dim(s2)), length(orig_shape) - 1L)
  expect_identical(dim(s3), rev(orig_shape))
})

test_that("non-point tr_sample errors cleanly, NA points align, and 0-feature vectors work", {
  r <- tr_rast(matrix(as.double(1:16), 4, 4, byrow = TRUE),
               ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:4326", names = "b1")
  line_v <- tr_vect("LINESTRING (0.5 0.5, 3.5 3.5)", crs = "EPSG:4326")
  expect_error(tr_sample(r, line_v), "Point")

  pts_na <- tr_vect(
    data.frame(x = c(0.5, NA, 3.5), y = c(3.5, NA, 0.5), id = 1:3),
    crs = "EPSG:4326"
  )
  smp <- tr_sample(r, pts_na, bind = TRUE)
  expect_identical(nrow(smp), 3L)
  expect_equal(smp$b1[1L], 1)
  expect_true(is.na(smp$b1[2L]))
  expect_equal(smp$b1[3L], 16)

  v_empty <- pts_na[integer(0)]
  expect_identical(dim(v_empty), c(0L, 1L))
  expect_identical(nrow(as.data.frame(v_empty)), 0L)
  expect_identical(length(tr_wkb(v_empty)), 0L)
  expect_identical(length(tr_wkt(v_empty)), 0L)
})

test_that("remote Zarr SparseObjects streaming and SpatRaster band-subset bridge work", {
  r <- tr_rast(matrix(as.double(1:16), 4, 4, byrow = TRUE),
               ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:4326")
  zdir <- tempfile(fileext = ".zarr")
  on.exit(unlink(zdir, recursive = TRUE), add = TRUE)
  tr_write(r, zdir, driver = "Zarr")

  mock_fetch <- function(key, kind, off, len) {
    p <- file.path(zdir, key)
    if (!file.exists(p) || dir.exists(p)) return(NULL)
    bytes <- readBin(p, "raw", n = file.info(p)$size)
    if (identical(kind, "at")) {
      s1 <- floor(off) + 1
      if (s1 > length(bytes)) return(raw(0))
      return(bytes[seq.int(s1, min(length(bytes), floor(off + len)))])
    }
    bytes
  }
  rz <- tr_rast_zarr_remote("https://example.invalid/test.zarr", fetch_obj_fn = mock_fetch)
  expect_identical(dim(rz), c(4L, 4L, 1L))
  expect_equal(as.matrix(rz, wide = TRUE), matrix(as.double(1:16), 4, 4, byrow = TRUE))

  drv <- tr_drivers()
  expect_true(all(drv$read | drv$write))
})

test_that("SpatRaster disk band-subset bridge preserves selected band only", {
  skip_if_not_installed("terra")

  tf <- tempfile(fileext = ".tif")
  on.exit(unlink(tf), add = TRUE)
  r2b <- tr_rast(array(as.double(1:32), dim = c(4, 4, 2)),
                 ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:4326", names = c("a", "b"))
  tr_write(r2b, tf)
  sr_b2 <- terra::rast(tf)[[2L]]
  back_b2 <- as_terrio(sr_b2)
  expect_identical(dim(back_b2), c(4L, 4L, 1L))
  expect_identical(names(back_b2), "b")
})

test_that("zonal mean/sd, staged Zarr overwrite, sparse validation, and remote redirect guards hold", {
  # 1. Exact tr_zonal mean & population standard deviation on bottom-left 2x2 cells:
  # Grid rows (top-down): [1,2,3,4], [5,6,7,8], [9,10,11,12], [13,14,15,16]
  # Polygon [0,2] x [0,2] covers bottom-left 2x2 cells c(9, 10, 13, 14):
  # Exact mean = 11.5; exact population sd = sqrt(((9-11.5)^2 + (10-11.5)^2 + (13-11.5)^2 + (14-11.5)^2) / 4) = sqrt(4.25)
  r <- tr_rast(matrix(as.double(1:16), 4, 4, byrow = TRUE), ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:4326")
  poly <- tr_vect("POLYGON ((0 0, 2 0, 2 2, 0 2, 0 0))", crs = "EPSG:4326")
  expected_cells <- c(9.0, 10.0, 13.0, 14.0)
  expected_mean <- mean(expected_cells)
  expected_pop_sd <- sqrt(mean((expected_cells - expected_mean)^2))

  z_unw <- tr_zonal(r, poly, stats = c("mean", "sd"), weights = "none")
  expect_equal(z_unw[[1L]], expected_mean, tolerance = 1e-6)
  expect_equal(z_unw[[2L]], expected_pop_sd, tolerance = 1e-6)

  z_area <- tr_zonal(r, poly, stats = c("mean", "sd"), weights = "area")
  expect_equal(z_area[[1L]], expected_mean, tolerance = 1e-6)
  expect_equal(z_area[[2L]], expected_pop_sd, tolerance = 1e-6)

  w_rast <- tr_rast(matrix(2.0, 4, 4), ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:4326")
  z_wr <- tr_zonal(r, poly, stats = c("mean", "sd"), weights = "area", weight_rast = w_rast)
  expect_equal(z_wr[[1L]], expected_mean, tolerance = 1e-6)
  expect_equal(z_wr[[2L]], expected_pop_sd, tolerance = 1e-6)

  # 2. Lazy Zarr self-overwrite captures expected values BEFORE writing and preserves all chunks
  z_self <- tempfile(fileext = ".zarr")
  z_sliced <- tempfile(fileext = ".zarr")
  on.exit(unlink(c(z_self, z_sliced), recursive = TRUE), add = TRUE)
  tr_write(r, z_self, driver = "Zarr")

  cb <- tr_cube(z_self)
  expected_cube_vals <- as.numeric(as.array(cb))
  expect_identical(length(expected_cube_vals), 16L)
  tr_write(cb, z_self, overwrite = TRUE)
  expect_equal(as.numeric(as.array(tr_cube(z_self))), expected_cube_vals)

  cb_sub <- tr_slice(tr_cube(z_self), 1L, 2L, 2L)
  expected_sub <- as.array(cb_sub)
  tr_write(cb_sub, z_sliced)
  expect_equal(dim(tr_cube(z_sliced)), c(2L, 4L))
  expect_equal(as.array(tr_cube(z_sliced)), expected_sub)

  # 3. tr_rasterize(..., update = TRUE) burns onto existing template without error
  r_burned <- tr_rasterize(poly, r, burn = 99.0, update = TRUE)
  m_burned <- as.matrix(r_burned, wide = TRUE)
  expect_equal(m_burned[3:4, 1:2], matrix(99.0, 2L, 2L))
  expect_equal(m_burned[1:2, 1:2], matrix(c(1, 2, 5, 6), 2L, 2L, byrow = TRUE))

  # 4. tr_project_xy preserves leading non-coordinate columns in data.frame
  df_in <- data.frame(id = 7L, x = -99.1332, y = 19.4326, tag = "cdmx", stringsAsFactors = FALSE)
  df_prj <- tr_project_xy(df_in, "EPSG:4326", "EPSG:3857")
  expect_identical(df_prj$id, 7L)
  expect_identical(df_prj$tag, "cdmx")
  expect_equal(df_prj$x, -11035458.5008, tolerance = 1e-2)

  # 5. Masked crop on a uint8 raster without nodata keeps interior values and fills outside cells
  #    with 0, as `gdalwarp -cutline -crop_to_cutline` does (GDAL 3.11.4)
  m_u8 <- matrix(c(255, 255, 10, 10), nrow = 2, ncol = 2, byrow = TRUE)
  r_u8 <- tr_rast(m_u8, ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:4326", data_type = "uint8")
  l_poly <- tr_vect("POLYGON ((0 0, 1 0, 1 1, 2 1, 2 2, 0 2, 0 0))", crs = "EPSG:4326")
  mat_masked <- as.matrix(tr_crop(r_u8, l_poly, mask = TRUE), wide = TRUE)
  expect_equal(mat_masked[1, 1], 255)
  expect_equal(mat_masked[2, 1], 10)
  expect_equal(mat_masked[2, 2], 0)

  # 6. Singleton 1-row as.matrix(..., wide = TRUE), empty band rejection, and lazy CRS override keeping overviews
  r_1row <- tr_rast(matrix(as.double(1:3), nrow = 1, ncol = 3), crs = "EPSG:4326")
  expect_identical(dim(as.matrix(r_1row, wide = TRUE)), c(1L, 3L))
  expect_error(r_1row[integer(0)], "non-empty")

  tf_cog <- tempfile(fileext = ".tif")
  on.exit(unlink(tf_cog), add = TRUE)
  r_big <- tr_rast(matrix(as.double(seq_len(128L * 128L)), 128L, 128L), ext = c(xmin = 0, ymin = 0, xmax = 128, ymax = 128), crs = "EPSG:4326")
  tr_write(r_big, tf_cog, cog = TRUE, tile_size = 64L, overviews = 2L)
  r_lazy <- tr_rast(tf_cog)
  expect_gte(nrow(tr_overviews(r_lazy)), 1L)
  tr_crs(r_lazy) <- "EPSG:3857"
  names(r_lazy) <- "elev_renamed"
  w_ov0 <- tr_window(r_lazy, 0L, 0L, 16L, 16L, overview = 0L)
  expect_identical(dim(w_ov0), c(16L, 16L, 1L))
  expect_identical(names(w_ov0), "elev_renamed")
  expect_identical(tr_crs(w_ov0)$epsg, 3857L)
  expect_identical(tr_info(r_lazy, stats = FALSE)$bands$description, "elev_renamed")

  # 7. GeoJSON `ext = c(xmin, xmax, ymin, ymax)` + skip/max_features filtering and RDS persistence
  gj <- '{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"id":1},"geometry":{"type":"Point","coordinates":[0,0]}},{"type":"Feature","properties":{"id":2},"geometry":{"type":"Point","coordinates":[0.5,0.5]}},{"type":"Feature","properties":{"id":3},"geometry":{"type":"Point","coordinates":[10,10]}}]}'
  tf_gj <- tempfile(fileext = ".geojson")
  on.exit(unlink(tf_gj), add = TRUE)
  writeLines(gj, tf_gj)
  v_gj <- tr_vect(tf_gj, ext = c(xmin = -1, ymin = -1, xmax = 1, ymax = 1), skip = 1L, max_features = 1L)
  expect_identical(nrow(v_gj), 1L)
  expect_equal(as.data.frame(v_gj)$id, 2)

  tf_rds <- tempfile(fileext = ".rds")
  on.exit(unlink(tf_rds), add = TRUE)
  saveRDS(v_gj, tf_rds)
  v_gj_rds <- readRDS(tf_rds)
  expect_identical(nrow(v_gj_rds), 1L)
  expect_equal(as.data.frame(v_gj_rds)$id, 2)

  # as.data.frame(..., geom = "wkt") does not clobber an existing "geometry" attribute column
  v_gattr <- tr_vect("POINT (1 2)", attrs = data.frame(geometry = "attr_label", stringsAsFactors = FALSE), crs = "EPSG:4326")
  df_gattr <- as.data.frame(v_gattr, geom = "wkt")
  expect_identical(df_gattr$geometry, "attr_label")
  expect_match(df_gattr$wkt_geometry, "^POINT")

  # 8. Input validation: nodata bounds, TrSparse retried short insert, block_size, ObjectRange, and redirect helpers
  expect_error(tr_rast(matrix(c(NA_real_, 1), 1, 2), data_type = "uint8", nodata = 1e-10), "integral")
  expect_error(tr_rast(matrix(c(NA_real_, 1), 1, 2), data_type = "float32", nodata = 1e40), "Float32")
  expect_error(tr_rast(matrix(c(2^64, 1), 1, 2), data_type = "uint64"), "outside the representable range")
  expect_error(
    tr_rast("https://example.invalid/bad.tif", file_size = 1024.5, fetch_fn = function(o, l) raw(l)),
    "integral byte count"
  )

  # TrSparse rejects invalid block_size (< 1024 when non-zero) and keeps pending_lengths across failed short inserts
  expect_error(terrio:::TrSparse$new(4096, 512), ">= 1024")
  sp_test <- terrio:::TrSparse$new(8192, 1024)
  try(terrio:::TrRast$from_sparse(sp_test), silent = TRUE)
  req <- sp_test$missing_ranges()
  expect_gt(length(req$offset), 0L)
  expect_error(sp_test$insert(req$offset[1L], raw(10L)), "Incomplete byte-range fetch")
  # Retrying the same short buffer WITHOUT calling missing_ranges() must STILL fail
  expect_error(sp_test$insert(req$offset[1L], raw(10L)), "Incomplete byte-range fetch")

  # .tr_sparse_drive succeeds on exact `max_rounds == 1L` boundary via final post-fetch op_fn()
  cog_bytes_local <- readBin(tf_cog, "raw", file.info(tf_cog)$size)
  sp_1 <- terrio:::TrSparse$new(as.double(length(cog_bytes_local)), 65536.0)
  h_1round <- terrio:::.tr_sparse_drive(
    sp_1,
    function(off, len) cog_bytes_local[(as.integer(off) + 1L):min(length(cog_bytes_local), as.integer(off + len))],
    function() terrio:::TrRast$from_sparse(sp_1),
    max_rounds = 1L
  )
  expect_identical(h_1round$dims(), c(128L, 128L, 1L))

  # TrSparseObjects rejects NaN / negative offset or length
  objs_bad <- terrio:::TrSparseObjects$new()
  expect_error(objs_bad$insert("zarr.json", "at", -1, 10, raw(10)), "non-negative integral")
  expect_error(objs_bad$insert("zarr.json", "suffix", 0, NaN, raw(0)), "non-negative integral")

  # Cross-origin redirect credential stripping & zero-length range short-circuit & non-HTTP scheme block
  stripped <- terrio:::.tr_strip_cross_origin_auth(c(
    Authorization = "Bearer secret",
    Cookie = "sid=123",
    `X-Custom` = "keep"
  ))
  expect_identical(names(stripped), "X-Custom")
  expect_identical(terrio:::.tr_default_fetch_range("https://example.invalid/x.tif", 0, 0), raw(0))
  expect_error(terrio:::.tr_resolve_redirect_url("https://a.example/x", "file:///etc/passwd"), "non-HTTP")

  # Idempotent package load hook registration does not accumulate duplicate hooks
  ev_wk <- packageEvent("wk", "onLoad")
  terrio:::s3_register_optional("wk", "as_wkb", "terrio_vect")
  n_hooks_before <- length(getHook(ev_wk))
  terrio:::s3_register_optional("wk", "as_wkb", "terrio_vect")
  expect_identical(length(getHook(ev_wk)), n_hooks_before)
})
