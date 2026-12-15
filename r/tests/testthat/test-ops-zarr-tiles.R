# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

test_that("tr_project_xy matches exact analytical Web Mercator meters and sf::sf_project", {
  lon <- -99.1332
  lat <- 19.4326
  a_wgs84 <- 6378137.0
  expected_x <- a_wgs84 * (lon * pi / 180.0)
  expected_y <- a_wgs84 * log(tan(pi / 4.0 + (lat * pi / 180.0) / 2.0))

  xy_3857 <- tr_project_xy(cbind(lon, lat), "EPSG:4326", "EPSG:3857")
  expect_equal(as.numeric(xy_3857), c(expected_x, expected_y), tolerance = 1e-3)

  xy_back <- tr_project_xy(xy_3857, "EPSG:3857", "EPSG:4326")
  expect_equal(as.numeric(xy_back), c(lon, lat), tolerance = 1e-9)

  if (requireNamespace("sf", quietly = TRUE)) {
    sf_xy <- sf::sf_project("EPSG:4326", "EPSG:3857", cbind(lon, lat))
    expect_equal(as.numeric(xy_3857), as.numeric(sf_xy), tolerance = 1e-3)
  }
})

test_that("tr_warp verifies projected Web Mercator extent, pixel values, and terra::project parity", {
  # Smooth linear lat/lon field on [-100, -98] x [18, 20]: values strictly in [100, 114]
  lons <- seq(-99.95, -98.05, length.out = 20L)
  lats <- seq(19.95, 18.05, length.out = 20L)
  m <- outer(lats, lons, function(lat, lon) 100.0 + 2.0 * (lon + 100.0) + 5.0 * (lat - 18.0))
  r <- tr_rast(m, ext = c(xmin = -100, ymin = 18, xmax = -98, ymax = 20), crs = "EPSG:4326", names = "field")

  rw <- tr_warp(r, "EPSG:3857", method = "bilinear")
  expect_identical(tr_crs(rw)$epsg, 3857L)

  corners_3857 <- unname(tr_project_xy(cbind(c(-100, -98), c(18, 20)), "EPSG:4326", "EPSG:3857"))
  ext_w <- as.double(tr_ext(rw))[c(1L, 3L, 2L, 4L)]
  expect_equal(ext_w[1L], corners_3857[1L, 1L], tolerance = 1.0)
  expect_equal(ext_w[2L], corners_3857[2L, 1L], tolerance = 1.0)
  expect_equal(ext_w[3L], corners_3857[1L, 2L], tolerance = 1.0)
  expect_equal(ext_w[4L], corners_3857[2L, 2L], tolerance = 1.0)

  vals_w <- tr_values(rw)
  finite_w <- vals_w[is.finite(vals_w)]
  expect_gt(length(finite_w), 200L)
  expect_gte(min(finite_w), 99.5)
  expect_lte(max(finite_w), 114.5)

  if (requireNamespace("terra", quietly = TRUE)) {
    tmpl <- tr_rast(
      matrix(0.0, 16L, 16L),
      ext = c(xmin = corners_3857[1L, 1L], ymin = corners_3857[1L, 2L], xmax = corners_3857[2L, 1L], ymax = corners_3857[2L, 2L]),
      crs = "EPSG:3857"
    )
    rw_tmpl <- tr_warp(r, tmpl, method = "bilinear")
    sr_warped <- terra::project(as_terra(r), as_terra(tmpl), method = "bilinear")
    m_tr <- as.matrix(rw_tmpl, wide = TRUE)[2:15, 2:15]
    m_te <- matrix(terra::values(sr_warped), 16L, 16L, byrow = TRUE)[2:15, 2:15]
    expect_equal(m_tr, m_te, tolerance = 5e-2)
  }
})

test_that("tr_crop, tr_rasterize, tr_sample, tr_contour, and all 6 tr_dem products match analytical solutions", {
  # Crop + Polygon mask
  r10 <- tr_rast(matrix(10, 10, 10), ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10), crs = "EPSG:4326")
  poly <- tr_vect("POLYGON ((2 2, 8 2, 8 8, 2 8, 2 2))", crs = "EPSG:4326")
  rc <- tr_crop(r10, poly, mask = TRUE)
  expect_identical(dim(rc), c(6L, 6L, 1L))
  expect_true(all(tr_values(rc) == 10))

  # Rasterize constant burn
  burned <- tr_rasterize(poly, r10, burn = 7, nodata = 0)
  expect_equal(sum(tr_values(burned) == 7, na.rm = TRUE), 36L)

  # Point sampling (nearest + bilinear)
  r_grid <- tr_rast(matrix(as.double(1:16), 4, 4, byrow = TRUE),
                    ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:4326", names = "v")
  smp <- tr_sample(r_grid, cbind(c(0.5, 3.5), c(3.5, 0.5)), method = "nearest")
  expect_equal(smp$v, c(1, 16))
  smp_bi <- tr_sample(r_grid, cbind(1.0, 3.0), method = "bilinear")
  expect_equal(smp_bi$v, mean(c(1, 2, 5, 6)), tolerance = 1e-6)

  # Contours on an eastward planar ramp z(x, y) = 10 * x over [0, 100] x [0, 100]
  # Cell centers at x = 5, 15, ..., 95 -> z = 50, 150, ..., 950
  xs_c <- seq(5, 95, by = 10)
  ramp_c <- matrix(rep(10.0 * xs_c, each = 10L), nrow = 10L, ncol = 10L)
  r_ramp <- tr_rast(ramp_c, ext = c(xmin = 0, ymin = 0, xmax = 100, ymax = 100), crs = "EPSG:3857")
  ct <- tr_contour(r_ramp, levels = c(250, 500, 750))
  ct_df <- as.data.frame(ct, geom = "wkt")
  expect_equal(sort(ct_df$ELEV), c(250, 500, 750))
  wkt_500 <- ct_df$geometry[ct_df$ELEV == 500]
  nums_500 <- as.numeric(regmatches(wkt_500, gregexpr("[-0-9.]+", wkt_500))[[1L]])
  x_coords_500 <- nums_500[seq(1L, length(nums_500), by = 2L)]
  expect_equal(x_coords_500, rep(50.0, length(x_coords_500)), tolerance = 1e-4)

  iso <- tr_contour(r_ramp, interval = 250, polygons = TRUE)
  expect_gte(dim(iso)[1L], 3L)

  # Analytical tilted plane z(x, y) = 3*x + 4*y on 20x20 grid (cell_size = 10 m):
  # dz/dx = 3, dz/dy = 4, |grad z| = 5
  x_centers <- seq(5, 195, by = 10)
  y_centers <- seq(195, 5, by = -10)
  plane_mat <- outer(y_centers, x_centers, function(y, x) 3.0 * x + 4.0 * y)
  dem_plane <- tr_rast(plane_mat, ext = c(xmin = 0, ymin = 0, xmax = 200, ymax = 200), crs = "EPSG:3857")

  # 1. Slope: exact degrees = atan(5) * 180 / pi, exact percent = 500%
  slp_deg <- as.matrix(tr_dem(dem_plane, "slope"), wide = TRUE)[3:18, 3:18]
  expect_equal(slp_deg, matrix(atan(5.0) * 180.0 / pi, 16L, 16L), tolerance = 1e-4)
  slp_pct <- as.matrix(tr_dem(dem_plane, "slope", slope_percent = TRUE), wide = TRUE)[3:18, 3:18]
  expect_equal(slp_pct, matrix(500.0, 16L, 16L), tolerance = 1e-3)

  # 2. Aspect: uphill is NE (atan2(3, 4) = 36.8698976 deg), so downslope aspect = 216.8698976 deg
  expected_aspect <- 180.0 + atan2(3.0, 4.0) * 180.0 / pi
  asp_mat <- as.matrix(tr_dem(dem_plane, "aspect"), wide = TRUE)[3:18, 3:18]
  expect_equal(asp_mat, matrix(expected_aspect, 16L, 16L), tolerance = 1e-4)

  # 3. TPI: identically 0 on any linear plane
  tpi_mat <- as.matrix(tr_dem(dem_plane, "TPI"), wide = TRUE)[3:18, 3:18]
  expect_equal(tpi_mat, matrix(0.0, 16L, 16L), tolerance = 1e-5)

  # 4. TRI: 8 neighbor deltas are +/-30, +/-40, +/-70, +/-10
  # Riley = sqrt(2 * (30^2 + 40^2 + 70^2 + 10^2)) = sqrt(15000); Wilson = 2*(30+40+70+10)/8 = 37.5
  tri_riley <- as.matrix(tr_dem(dem_plane, "TRI", alg = "riley"), wide = TRUE)[3:18, 3:18]
  expect_equal(tri_riley, matrix(sqrt(15000.0), 16L, 16L), tolerance = 1e-3)
  tri_wilson <- as.matrix(tr_dem(dem_plane, "TRI", alg = "wilson"), wide = TRUE)[3:18, 3:18]
  expect_equal(tri_wilson, matrix(37.5, 16L, 16L), tolerance = 1e-4)

  # 5. Roughness: max(z_nbr) - min(z_nbr) = (+70) - (-70) = 140
  rough_mat <- as.matrix(tr_dem(dem_plane, "roughness"), wide = TRUE)[3:18, 3:18]
  expect_equal(rough_mat, matrix(140.0, 16L, 16L), tolerance = 1e-4)

  # 6. Hillshade: constant positive reflectance across planar interior; on flat terrain = ~180.3 / 181
  hs_plane <- as.matrix(tr_dem(dem_plane, "hillshade", azimuth = 216.8698976, altitude = 45), wide = TRUE)[3:18, 3:18]
  expect_lt(max(hs_plane) - min(hs_plane), 1e-3)
  expect_gt(hs_plane[1L, 1L], 180.0)
  dem_flat <- tr_rast(matrix(100.0, 10L, 10L), ext = c(xmin = 0, ymin = 0, xmax = 100, ymax = 100), crs = "EPSG:3857")
  hs_flat <- as.matrix(tr_dem(dem_flat, "hillshade", azimuth = 315, altitude = 45), wide = TRUE)[3:8, 3:8]
  expect_equal(hs_flat, matrix(hs_flat[1L, 1L], 6L, 6L), tolerance = 1e-5)
  expect_equal(hs_flat[1L, 1L], 255.0 * sin(45.0 * pi / 180.0), tolerance = 1.5)

  if (requireNamespace("terra", quietly = TRUE)) {
    sr_plane <- as_terra(dem_plane)
    te_slp <- matrix(terra::values(terra::terrain(sr_plane, "slope", unit = "degrees")), 20L, 20L, byrow = TRUE)[3:18, 3:18]
    te_asp <- matrix(terra::values(terra::terrain(sr_plane, "aspect", unit = "degrees")), 20L, 20L, byrow = TRUE)[3:18, 3:18]
    te_tpi <- matrix(terra::values(terra::terrain(sr_plane, "TPI")), 20L, 20L, byrow = TRUE)[3:18, 3:18]
    te_rgh <- matrix(terra::values(terra::terrain(sr_plane, "roughness")), 20L, 20L, byrow = TRUE)[3:18, 3:18]
    expect_equal(slp_deg, te_slp, tolerance = 1e-4)
    expect_equal(asp_mat, te_asp, tolerance = 1e-4)
    expect_equal(tpi_mat, te_tpi, tolerance = 1e-5)
    expect_equal(rough_mat, te_rgh, tolerance = 1e-4)
  }
})

test_that("tr_zonal computes exact fractional pixel-area coverage reductions", {
  r <- tr_rast(matrix(c(10, 30, 20, 40), nrow = 2, ncol = 2, byrow = TRUE),
               ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:3857")
  zone <- tr_vect("POLYGON ((0 1, 1.5 1, 1.5 2, 0 2, 0 1))", crs = "EPSG:3857")
  zres <- tr_zonal(r, zone, stats = c("mean", "sum", "min", "max", "quantile_50"), weights = "area")
  expect_equal(zres$mean, (1.0 * 10 + 0.5 * 30) / 1.5, tolerance = 1e-6)
  expect_equal(zres$sum, 1.0 * 10 + 0.5 * 30, tolerance = 1e-6)
  expect_equal(zres$min, 10)
  expect_equal(zres$max, 30)
})

test_that("Zarr v2/v3 GeoZarr cubes and PMTiles archives work and rehydrate across saveRDS / readRDS", {
  arr <- array(as.double(seq_len(24)), dim = c(3, 4, 2))
  r <- tr_rast(arr, ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 3), crs = "EPSG:4326")

  zdir <- tempfile(fileext = ".zarr")
  on.exit(unlink(zdir, recursive = TRUE), add = TRUE)
  tr_write(
    r,
    zdir,
    driver = "Zarr",
    compress = "ZSTD",
    options = c(FORMAT = "ZARR_V3", GEOREFERENCING_CONVENTION = "SPATIAL_PROJ")
  )

  rz <- tr_rast(zdir)
  expect_identical(dim(rz), c(3L, 4L, 2L))
  expect_equal(as.numeric(as.array(rz)), as.numeric(arr))

  cb <- tr_cube(zdir)
  expect_s3_class(cb, "terrio_cube")
  cb_sliced <- tr_slice(cb, 1L, start = 1L, count = 2L)
  expected_slice <- as.array(cb_sliced)

  rds_cb <- tempfile(fileext = ".rds")
  on.exit(unlink(rds_cb), add = TRUE)
  saveRDS(cb_sliced, rds_cb)
  cb_reloaded <- readRDS(rds_cb)
  expect_equal(as.array(cb_reloaded), expected_slice)

  # PMTiles v3 raster archive + RDS pointer rehydration
  r_u8 <- tr_rast(matrix(as.double(1:64), 8, 8),
                  ext = c(xmin = -1, ymin = -1, xmax = 1, ymax = 1), crs = "EPSG:4326", data_type = "uint8")
  pm_path <- tempfile(fileext = ".pmtiles")
  on.exit(unlink(pm_path), add = TRUE)
  tr_write(r_u8, pm_path, driver = "PMTiles")
  tiles <- tr_tiles(pm_path)
  expect_s3_class(tiles, "terrio_tiles")
  expect_identical(tr_info(tiles)$driver, "PMTiles")

  rds_pm <- tempfile(fileext = ".rds")
  on.exit(unlink(rds_pm), add = TRUE)
  saveRDS(tiles, rds_pm)
  tiles_reloaded <- readRDS(rds_pm)
  expect_identical(tr_info(tiles_reloaded)$driver, "PMTiles")
})
