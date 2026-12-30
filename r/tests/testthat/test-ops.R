# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

test_that("tr_transform_points matches exact analytical Web Mercator meters and sf::sf_project", {
  lon <- -99.1332
  lat <- 19.4326
  a_wgs84 <- 6378137.0
  expected_x <- a_wgs84 * (lon * pi / 180.0)
  expected_y <- a_wgs84 * log(tan(pi / 4.0 + (lat * pi / 180.0) / 2.0))

  xy_3857 <- tr_transform_points(cbind(x = lon, y = lat), src_crs = "EPSG:4326", dst_crs = "EPSG:3857")
  expect_equal(as.numeric(xy_3857), c(expected_x, expected_y), tolerance = 1e-3)

  xy_back <- tr_transform_points(xy_3857, src_crs = "EPSG:3857", dst_crs = "EPSG:4326")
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
  r <- tr_raster(m, ext = c(xmin = -100, ymin = 18, xmax = -98, ymax = 20), crs = "EPSG:4326", names = "field")

  rw <- tr_warp(r, "EPSG:3857", resampling = "bilinear")
  expect_identical(tr_crs(rw)$epsg, 3857L)

  corners_3857 <- unname(tr_transform_points(cbind(c(-100, -98), c(18, 20)), src_crs = "EPSG:4326", dst_crs = "EPSG:3857"))
  ext_w <- as.double(tr_bounds(rw))[c(1L, 3L, 2L, 4L)]
  # The output grid covers the transformed corners to within one output pixel.
  px <- (ext_w[2L] - ext_w[1L]) / dim(rw)[2L]
  py <- (ext_w[4L] - ext_w[3L]) / dim(rw)[1L]
  expect_lte(abs(ext_w[1L] - corners_3857[1L, 1L]), px)
  expect_lte(abs(ext_w[2L] - corners_3857[2L, 1L]), px)
  expect_lte(abs(ext_w[3L] - corners_3857[1L, 2L]), py)
  expect_lte(abs(ext_w[4L] - corners_3857[2L, 2L]), py)

  vals_w <- as.numeric(tr_read(rw))
  finite_w <- vals_w[is.finite(vals_w)]
  expect_gt(length(finite_w), 200L)
  expect_gte(min(finite_w), 99.5)
  expect_lte(max(finite_w), 114.5)

  if (requireNamespace("terra", quietly = TRUE)) {
    tmpl <- tr_raster(
      matrix(0.0, 16L, 16L),
      ext = c(xmin = corners_3857[1L, 1L], ymin = corners_3857[1L, 2L], xmax = corners_3857[2L, 1L], ymax = corners_3857[2L, 2L]),
      crs = "EPSG:3857"
    )
    rw_tmpl <- tr_warp(r, tmpl, resampling = "bilinear")
    sr_warped <- terra::project(as_terra(r), as_terra(tmpl), method = "bilinear")
    m_tr <- as.matrix(rw_tmpl)[2:15, 2:15]
    m_te <- matrix(terra::values(sr_warped), 16L, 16L, byrow = TRUE)[2:15, 2:15]
    expect_equal(m_tr, m_te, tolerance = 5e-2)
  }
})

test_that("tr_clip(mask = TRUE) (gdalwarp -cutline -crop_to_cutline) and all 6 tr_dem products match analytical solutions", {
  # Crop + Polygon mask
  r10 <- tr_raster(matrix(10, 10, 10), ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10), crs = "EPSG:4326")
  poly <- tr_vector("POLYGON ((2 2, 8 2, 8 8, 2 8, 2 2))", crs = "EPSG:4326")
  rc <- tr_clip(r10, poly, mask = TRUE)
  expect_identical(dim(rc), c(6L, 6L, 1L))
  expect_true(all(as.numeric(tr_read(rc)) == 10))

  # Analytical tilted plane z(x, y) = 3*x + 4*y on 20x20 grid (cell_size = 10 m):
  # dz/dx = 3, dz/dy = 4, |grad z| = 5
  x_centers <- seq(5, 195, by = 10)
  y_centers <- seq(195, 5, by = -10)
  plane_mat <- outer(y_centers, x_centers, function(y, x) 3.0 * x + 4.0 * y)
  dem_plane <- tr_raster(plane_mat, ext = c(xmin = 0, ymin = 0, xmax = 200, ymax = 200), crs = "EPSG:3857")

  # 1. Slope: exact degrees = atan(5) * 180 / pi, exact percent = 500%
  slp_deg <- as.matrix(tr_dem(dem_plane, "slope"))[3:18, 3:18]
  expect_equal(slp_deg, matrix(atan(5.0) * 180.0 / pi, 16L, 16L), tolerance = 1e-4)
  slp_pct <- as.matrix(tr_dem(dem_plane, "slope", percent = TRUE))[3:18, 3:18]
  expect_equal(slp_pct, matrix(500.0, 16L, 16L), tolerance = 1e-3)

  # 2. Aspect: uphill is NE (atan2(3, 4) = 36.8698976 deg), so downslope aspect = 216.8698976 deg
  expected_aspect <- 180.0 + atan2(3.0, 4.0) * 180.0 / pi
  asp_mat <- as.matrix(tr_dem(dem_plane, "aspect"))[3:18, 3:18]
  expect_equal(asp_mat, matrix(expected_aspect, 16L, 16L), tolerance = 1e-4)

  # 3. TPI: identically 0 on any linear plane
  tpi_mat <- as.matrix(tr_dem(dem_plane, "TPI"))[3:18, 3:18]
  expect_equal(tpi_mat, matrix(0.0, 16L, 16L), tolerance = 1e-5)

  # 4. TRI: 8 neighbor deltas are +/-30, +/-40, +/-70, +/-10
  # Riley = sqrt(2 * (30^2 + 40^2 + 70^2 + 10^2)) = sqrt(15000); Wilson = 2*(30+40+70+10)/8 = 37.5
  tri_riley <- as.matrix(tr_dem(dem_plane, "TRI", alg = "riley"))[3:18, 3:18]
  expect_equal(tri_riley, matrix(sqrt(15000.0), 16L, 16L), tolerance = 1e-3)
  tri_wilson <- as.matrix(tr_dem(dem_plane, "TRI", alg = "wilson"))[3:18, 3:18]
  expect_equal(tri_wilson, matrix(37.5, 16L, 16L), tolerance = 1e-4)

  # 5. Roughness: max(z_nbr) - min(z_nbr) = (+70) - (-70) = 140
  rough_mat <- as.matrix(tr_dem(dem_plane, "roughness"))[3:18, 3:18]
  expect_equal(rough_mat, matrix(140.0, 16L, 16L), tolerance = 1e-4)

  # 6. Hillshade: constant positive reflectance across planar interior; on flat terrain = ~180.3 / 181
  hs_plane <- as.matrix(tr_dem(dem_plane, "hillshade", azimuth = 216.8698976, altitude = 45))[3:18, 3:18]
  expect_lt(max(hs_plane) - min(hs_plane), 1e-3)
  expect_gt(hs_plane[1L, 1L], 180.0)
  dem_flat <- tr_raster(matrix(100.0, 10L, 10L), ext = c(xmin = 0, ymin = 0, xmax = 100, ymax = 100), crs = "EPSG:3857")
  hs_flat <- as.matrix(tr_dem(dem_flat, "hillshade", azimuth = 315, altitude = 45))[3:8, 3:8]
  expect_equal(hs_flat, matrix(hs_flat[1L, 1L], 6L, 6L), tolerance = 1e-5)
  expect_lt(abs(hs_flat[1L, 1L] - 255.0 * sin(45.0 * pi / 180.0)), 1.5)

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

zonal_fixture <- function() {
  list(
    r = tr_raster(matrix(c(10, 30, 20, 40), nrow = 2, ncol = 2, byrow = TRUE),
                  ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:3857"),
    zone = tr_vector("POLYGON ((0 1, 1.5 1, 1.5 2, 0 2, 0 1))", crs = "EPSG:3857")
  )
}

test_that("tr_zonal_stats computes exact fractional pixel-area coverage reductions", {
  f <- zonal_fixture()
  zres <- as.data.frame(tr_zonal_stats(f$zone, f$r, stats = c("mean", "sum", "min", "max", "quantile_50"), fractional = TRUE))
  expect_equal(zres$raster1_b1_mean, (1.0 * 10 + 0.5 * 30) / 1.5, tolerance = 1e-6)
  expect_equal(zres$raster1_b1_sum, 1.0 * 10 + 0.5 * 30, tolerance = 1e-6)
  expect_equal(zres$raster1_b1_min, 10)
  expect_equal(zres$raster1_b1_max, 30)
})

test_that("tr_zonal_stats returns a terrio_vect with the zone attributes and core's field names", {
  r <- zonal_fixture()$r
  zone <- tr_vector("POLYGON ((0 0, 2 0, 2 2, 0 2, 0 0))", crs = "EPSG:3857", attrs = data.frame(id = 1L, mean = -1))
  z <- tr_zonal_stats(zone, r)
  expect_s3_class(z, "terrio_vect")
  expect_identical(names(z), c("id", "mean", paste0("raster1_b1_", c("count", "min", "max", "mean", "sum", "stddev"))))
  df <- as.data.frame(z)
  expect_equal(df$raster1_b1_sum, 100)
  expect_equal(df$mean, -1)
})

test_that("tr_zonal_stats names fields after prefixes for a list of rasters and each requested band", {
  f <- zonal_fixture()
  r2 <- tr_raster(array(c(1, 2, 3, 4, 5, 6, 7, 8), c(2, 2, 2)), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:3857")
  z <- tr_zonal_stats(f$zone, list(f$r, r2), prefixes = c("a", "b"), bands = 1L, stats = "max")
  expect_identical(names(z), c("a_b1_max", "b_b1_max"))
  z2 <- tr_zonal_stats(f$zone, r2, bands = 1:2, stats = "sum")
  expect_identical(names(z2), c("raster1_b1_sum", "raster1_b2_sum"))
  z_all <- tr_zonal_stats(f$zone, r2, stats = "sum")
  expect_identical(names(z_all), c("raster1_b1_sum", "raster1_b2_sum"))
  expect_error(tr_zonal_stats(f$zone, list(f$r, r2), prefixes = "a"), "one prefix per raster")
  expect_error(tr_zonal_stats(f$zone, f$r, prefixes = " "), "non-empty")
  expect_error(tr_zonal_stats(f$zone, list(f$r, r2), prefixes = c("a", "a")), "unique")
  expect_error(tr_zonal_stats(f$zone, r2, bands = c(1L, 1L)), "unique")
  expect_error(tr_zonal_stats(f$zone, f$r, bands = 0L), "bands")
})

test_that("tr_zonal_stats rounds statistics to decimal_places", {
  r <- tr_raster(matrix(c(1, 2, 2, 2), 2, 2), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:3857")
  zone <- tr_vector("POLYGON ((0 0, 2 0, 2 2, 0 2, 0 0))", crs = "EPSG:3857")
  z <- as.data.frame(tr_zonal_stats(zone, r, stats = "mean", decimal_places = 1L))
  expect_equal(z$raster1_b1_mean, 1.8)
})

test_that("tr_zonal_stats weighted statistics use weights and weight_band", {
  f <- zonal_fixture()
  w <- tr_raster(array(c(1, 1, 1, 1, 3, 1, 1, 1), c(2, 2, 2)), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:3857")
  z1 <- as.data.frame(tr_zonal_stats(f$zone, f$r, stats = "weighted_mean", weights = w, weight_band = 1L))
  z2 <- as.data.frame(tr_zonal_stats(f$zone, f$r, stats = "weighted_mean", weights = w, weight_band = 2L))
  expect_equal(z1$raster1_b1_weighted_mean, 20, tolerance = 1e-6)
  expect_equal(z2$raster1_b1_weighted_mean, (10 * 3 + 30 * 1) / 4, tolerance = 1e-6)
  expect_error(tr_zonal_stats(f$zone, f$r, stats = "weighted_mean", weights = w, weight_band = 3L))
})

test_that("tr_zonal_stats reprojects output geometries to dst_crs", {
  f <- zonal_fixture()
  z <- tr_zonal_stats(f$zone, f$r, stats = "sum", dst_crs = "EPSG:4326")
  expect_true(all(abs(unname(tr_bounds(z))) < 1))
})

test_that("tr_zonal_stats uses the named layer of the zones", {
  f <- zonal_fixture()
  expect_error(tr_zonal_stats(f$zone, f$r, layer = "no_such_layer"), "not found")
})

test_that("an unknown vector creation option is an error and writes nothing", {
  tf <- tempfile(fileext = ".geojson")
  on.exit(unlink(tf), add = TRUE)
  v <- tr_vector(cbind(x = 1:2, y = 1:2), crs = "EPSG:4326")
  expect_error(tr_write(v, tf, creation_options = c(NOT_AN_OPTION = "YES")), "NOT_AN_OPTION")
  expect_false(file.exists(tf))
})


test_that("tr_dem leaves edge cells as nodata unless compute_edges = TRUE, as gdaldem does", {
  m <- outer(1:6, 1:6, function(i, j) 3 * i + 4 * j)
  dem <- tr_raster(m, ext = c(xmin = 0, ymin = 0, xmax = 60, ymax = 60), crs = "EPSG:3857")
  slp <- as.matrix(tr_dem(dem, "slope"))
  expect_true(all(is.na(c(slp[1L, ], slp[6L, ], slp[, 1L], slp[, 6L]))))
  expect_false(anyNA(slp[2:5, 2:5]))
  expect_false(anyNA(as.matrix(tr_dem(dem, "slope", compute_edges = TRUE))))
  expect_error(tr_dem(dem, "slope", alg = "Wilson"), "gradient")
  expect_error(tr_dem(dem, "TPI", alg = "Horn"), "alg")
})

test_that("tr_dem validates exclusive options and a required processing, as terrio.dem does", {
  m <- outer(1:6, 1:6, function(i, j) 3 * i + 4 * j)
  dem <- tr_raster(m, ext = c(xmin = 0, ymin = 0, xmax = 60, ymax = 60), crs = "EPSG:3857")
  expect_error(tr_dem(dem), "processing")
  expect_error(tr_dem(dem, "hillshade", combined = TRUE, igor = TRUE), "exclude each other")
  expect_error(tr_dem(dem, "hillshade", multidirectional = TRUE, azimuth = 10), "azimuth")
  expect_error(tr_dem(dem, "hillshade", igor = TRUE, altitude = 10), "altitude")
  expect_error(tr_dem(dem, "color-relief"), "color_file")
  expect_error(tr_dem(dem, "slope", color_file = "x.txt"), "color_file")
  expect_error(tr_dem(dem, "slope", max_memory_mib = 8), "dst")
  expect_error(tr_dem(dem, "slope", dst = tempfile(fileext = ".vrt")), "VRT")
  expect_error(tr_dem(dem, "slope", dst = tempfile(fileext = ".tif"), format = "nope"), "driver")
  expect_error(tr_dem(dem, "slope", dst = tempfile(fileext = ".tif"), options = list(1)), "named")
  expect_error(
    tr_dem(dem, "slope", dst = tempfile(fileext = ".tif"), options = c(COMPRESS = "NONE", compress = "LZW")),
    "duplicate"
  )
  expect_true(is.finite(max(as.matrix(tr_dem(dem, "slope", xscale = 2, yscale = 3, compute_edges = TRUE)))))
})

test_that("tr_dem color-relief maps elevations through a gdaldem color file", {
  m <- matrix(seq(0, 100, length.out = 25), 5, 5)
  dem <- tr_raster(m, ext = c(xmin = 0, ymin = 0, xmax = 50, ymax = 50), crs = "EPSG:3857")
  cf <- tempfile(fileext = ".txt")
  on.exit(unlink(cf), add = TRUE)
  writeLines(c("0 0 0 0", "100 255 255 255"), cf)
  out <- tr_dem(dem, "color-relief", color_file = cf)
  expect_identical(dim(out)[3L], 3L)
  a <- tr_read(out)
  expect_equal(as.numeric(a[1L, 1L, 1L]), 0)
  expect_equal(as.numeric(a[5L, 5L, 1L]), 255)
  expect_identical(dim(tr_dem(dem, "color-relief", color_file = cf, alpha = TRUE))[3L], 4L)
})

test_that("tr_dem with dst writes the file and returns a lazy raster equal to the in-memory result", {
  m <- outer(1:12, 1:12, function(i, j) 3 * i^1.5 + 4 * j)
  dem <- tr_raster(m, ext = c(xmin = 0, ymin = 0, xmax = 120, ymax = 120), crs = "EPSG:3857")
  tf <- tempfile(fileext = ".tif")
  on.exit(unlink(tf), add = TRUE)
  out <- tr_dem(dem, "slope", dst = tf, compress = "DEFLATE", tile_size = 16L, options = list(PREDICTOR = 3))
  expect_true(file.exists(tf))
  expect_s3_class(out, "terrio_rast")
  expect_equal(as.matrix(out), as.matrix(tr_dem(dem, "slope")))
})

test_that("coordinates and grid sizes are read by name, never by guessed position", {
  expect_error(
    tr_transform_points(data.frame(lat = 19.4, lon = -99.1), src_crs = "EPSG:4326", dst_crs = "EPSG:3857"),
    "named `x` and `y`"
  )
  expect_equal(
    unname(tr_transform_points(c(-99.1, 19.4), src_crs = "EPSG:4326", dst_crs = "EPSG:3857")),
    unname(tr_transform_points(cbind(x = -99.1, y = 19.4), src_crs = "EPSG:4326", dst_crs = "EPSG:3857"))
  )
  r <- tr_raster(matrix(1, 4, 4), ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:3857")
  expect_error(tr_warp(r, res = c(1, 2)), "must be named")
  expect_error(tr_warp(r, size = c(2L, 3L)), "must be named")
  expect_identical(dim(tr_warp(r, size = c(height = 3L, width = 2L))), c(3L, 2L, 1L))
  expect_identical(dim(tr_warp(r, res = c(y = 2, x = 1))), c(2L, 4L, 1L))
})

test_that("points keep names, mask needs polygons, bad indices error, lat/lon matrices, overwrite is staged", {
  p <- tr_transform_points(c(y = 0, x = 10), src_crs = "EPSG:4326", dst_crs = "EPSG:4326")
  expect_equal(unname(p[1, ]), c(10, 0))

  r <- tr_raster(matrix(seq_len(100), 10, 10), ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10), crs = "EPSG:4326")
  expect_error(tr_clip(r, c(xmin = 2, ymin = 2, xmax = 8, ymax = 8), mask = TRUE), "needs polygons")

  pts <- tr_vector(cbind(x = 1:3, y = 1:3), crs = "EPSG:4326")
  expect_error(pts[c(1, 10)], "out of range")

  ll <- tr_vector(cbind(lat = 10, lon = 20), crs = "EPSG:4326")
  expect_equal(unname(tr_bounds(ll)[c("xmin", "ymin")]), c(20, 10))

  tf <- tempfile(fileext = ".tif")
  on.exit(unlink(tf), add = TRUE)
  tr_write(r, tf)
  before <- readBin(tf, "raw", file.size(tf))
  expect_error(tr_write(r, tf, overwrite = TRUE, driver = "NoSuchDriver"))
  expect_identical(readBin(tf, "raw", file.size(tf)), before)
})

test_that("shapefile overwrite keeps sidecars in step and crs applies to sf input", {
  d <- tempfile("shp")
  dir.create(d)
  on.exit(unlink(d, recursive = TRUE), add = TRUE)
  shp <- file.path(d, "pts.shp")
  tr_write(tr_vector(cbind(x = 1:3, y = 1:3), crs = "EPSG:4326"), shp)
  tr_write(tr_vector(cbind(x = 1:5, y = 1:5), crs = "EPSG:4326"), shp, overwrite = TRUE)
  expect_equal(dim(tr_vector(shp))[1L], 5L)
  expect_false(any(grepl("^\\.terrio_", list.files(d, all.files = TRUE))))

  skip_if_not_installed("sf")
  s <- sf::st_as_sf(data.frame(x = 1, y = 2), coords = c("x", "y"))
  expect_match(tr_crs(tr_vector(s, crs = "EPSG:3857"))$wkt, "Pseudo-Mercator")
})

test_that("a SpatVector's WKB round-trips", {
  skip_if_not_installed("terra")
  sv <- terra::vect(c("POLYGON ((0 0, 1 0, 1 1, 0 0))", "POLYGON ((0 1, 1 1, 1 2, 0 1))"), crs = "EPSG:4326")
  v <- as_terrio(sv)
  expect_equal(dim(v)[1L], 2L)
  expect_equal(as.numeric(tr_bounds(v)), c(0, 0, 1, 2))
})

test_that("a bbox in another CRS than the raster is an error in tr_clip", {
  skip_if_not_installed("sf")
  r <- tr_raster(matrix(1:100, 10, 10), ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10), crs = "EPSG:3857")
  b4326 <- sf::st_bbox(c(xmin = 1, ymin = 1, xmax = 2, ymax = 2), crs = sf::st_crs(4326))
  expect_error(tr_clip(r, b4326), "CRS differs")
  b3857 <- sf::st_bbox(c(xmin = 1, ymin = 1, xmax = 5, ymax = 5), crs = sf::st_crs(3857))
  expect_equal(dim(tr_clip(r, b3857))[1:2], c(4L, 4L))
})

test_that("crop refuses a raster y in another CRS, factor coordinates read by label, unused read filters refused", {
  r <- tr_raster(matrix(1:100, 10, 10), ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10), crs = "EPSG:3857")
  y4326 <- tr_raster(matrix(1:4, 2, 2), ext = c(xmin = 1, ymin = 1, xmax = 2, ymax = 2), crs = "EPSG:4326")
  expect_error(tr_clip(r, y4326), "CRS differs")
  y3857 <- tr_raster(matrix(1:4, 2, 2), ext = c(xmin = 1, ymin = 1, xmax = 5, ymax = 5), crs = "EPSG:3857")
  expect_equal(dim(tr_clip(r, y3857))[1:2], c(4L, 4L))

  df <- data.frame(x = factor(c("10", "20")), y = factor(c("5", "6")))
  v <- tr_vector(df, crs = "EPSG:4326")
  expect_equal(as.numeric(tr_bounds(v)), c(10, 5, 20, 6))

  expect_error(tr_vector("POINT (1 2)", ext = c(xmin = 0, ymin = 0, xmax = 1, ymax = 1)), "apply only")
  expect_error(tr_vector(cbind(x = 1:3, y = 1:3), max_features = 1L), "apply only")
})

test_that("geom_cols must name columns, numeric coordinates stay exact, cog with another driver refused", {
  df <- data.frame(lon = 0.1 + 0.2, lat = 1)
  expect_error(tr_vector(df, geom_cols = c("lng", "lat")), "geom_cols")
  v <- tr_vector(df, crs = "EPSG:4326")
  expect_identical(unname(tr_bounds(v))[1L], 0.1 + 0.2)
  r <- tr_raster(matrix(1:4, 2, 2), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:4326")
  expect_error(tr_write(r, tempfile(fileext = ".png"), driver = "PNG", cog = TRUE), "conflicts")
})

test_that("an out-of-range weight_band and arguments a file read would drop are refused", {
  r <- tr_raster(matrix(1:100, 10, 10), ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10), crs = "EPSG:4326")
  w2 <- tr_raster(array(1, c(10, 10, 2)), ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10), crs = "EPSG:4326")
  zones <- tr_vector("POLYGON ((1 1, 9 1, 9 9, 1 9, 1 1))", crs = "EPSG:4326")
  expect_error(tr_zonal_stats(zones, r, stats = "weighted_mean", weights = w2, weight_band = 3L))

  f <- tempfile(fileext = ".tif")
  tr_write(r, f)
  expect_error(tr_raster(f, crs = "EPSG:3857"), "apply only")
  expect_error(tr_raster(readBin(f, "raw", file.size(f)), nodata = 0), "apply only")

  g <- tempfile(fileext = ".geojson")
  tr_write(zones, g)
  expect_error(tr_vector(g, crs = "EPSG:3857"), "carry their own")
})

test_that("bad overview factors are refused and a saved raster whose file is gone names it", {
  r <- tr_raster(matrix(1:64, 8, 8), ext = c(xmin = 0, ymin = 0, xmax = 8, ymax = 8), crs = "EPSG:4326")
  expect_error(tr_write(r, tempfile(fileext = ".tif"), overviews = -2L), ">= 2")
  expect_error(tr_write(r, tempfile(fileext = ".tif"), overviews = 1L), ">= 2")

  f <- tempfile(fileext = ".tif")
  tr_write(r, f)
  rds <- tempfile(fileext = ".rds")
  saveRDS(tr_raster(f), rds)
  unlink(f)
  expect_error(dim(readRDS(rds)), "Can't reopen")
})

test_that("band names match the band count, named matrices name coordinates, vector paths found without jsonlite", {
  expect_error(tr_raster(array(1, c(2, 2, 3)), names = "a"), "1 value\\(s\\) for 3 band")
  expect_error(tr_vector(cbind(id = 1:3, value = 4:6)), "coordinate columns")
  expect_equal(unname(tr_bounds(tr_vector(cbind(1:3, 4:6))))[c(1, 3)], c(1, 3))

  r <- tr_raster(matrix(1:4, 2, 2), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:4326")
  f <- tempfile(fileext = ".tif")
  tr_write(r, f)
  g <- tempfile(fileext = ".geojson")
  tr_write(tr_vector("POINT (1 2)", crs = "EPSG:4326"), g)
  # tr_info() without jsonlite: the JSON text, unparsed.
  unparsed <- function(x, ...) {
    list(json = if (grepl("geojson$", x)) .vect_handle(tr_vector(x))$info_json() else .with_rast_io(tr_raster(x), function(h) h$info_json(FALSE)))
  }
  local_mocked_bindings(tr_info = unparsed)
  expect_s3_class(as_terrio(g), "terrio_vect")
  expect_s3_class(as_terrio(f), "terrio_rast")
})

test_that("tr_transform_points() reads factor coordinates by label", {
  df <- data.frame(x = factor(c("10", "20")), y = factor(c("5", "6")))
  out <- tr_transform_points(df, "EPSG:4326", "EPSG:4326")
  expect_equal(out$x, c(10, 20))
  expect_equal(out$y, c(5, 6))
})

test_that("tr_raster() refuses read arguments for an existing raster and tracks its file", {
  r <- tr_raster(matrix(1:4, 2, 2), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:4326")
  expect_identical(tr_raster(r), r)
  expect_error(tr_raster(r, crs = "EPSG:3857"), "tr_assign_crs")
  expect_error(tr_raster(r, names = "a"), "names<-")
  expect_error(tr_raster(r, lazy = FALSE), "apply only")

  tf <- tempfile(fileext = ".tif")
  on.exit(unlink(tf), add = TRUE)
  tr_write(r, tf)
  r_lazy <- tr_raster(tf)
  expect_identical(terrio:::.env_field(r_lazy, "file_stamp"), terrio:::.file_stamp(tf))
  names(r_lazy) <- "renamed"
  expect_identical(terrio:::.env_field(r_lazy, "file_stamp"), terrio:::.file_stamp(tf))
  Sys.sleep(1.1)
  tr_write(tr_raster(matrix(5:8, 2, 2), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:4326"), tf, overwrite = TRUE)
  # The file was replaced: as_terra() must not hand terra the new file for this handle.
  expect_false(identical(terrio:::.env_field(r_lazy, "file_stamp"), terrio:::.file_stamp(tf)))
})

test_that("tr_transform_points() keeps a named 2-column matrix's column order", {
  m <- matrix(c(19.4326, -99.1332), nrow = 1L, dimnames = list(NULL, c("y", "x")))
  out <- tr_transform_points(m, src_crs = "EPSG:4326", dst_crs = "EPSG:3857")
  expect_identical(colnames(out), c("y", "x"))
  expect_lt(abs(out[1L, "x"] - 6378137 * -99.1332 * pi / 180), 1e-3)
})

test_that("tr_set_max_threads() refuses a count beyond the integer range", {
  expect_error(tr_set_max_threads(3e9), "single positive integer")
})

test_that("a long logical subscript and a multi-feature WKT element are refused", {
  r <- tr_raster(matrix(1:4, 2, 2), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:4326")
  expect_error(r[c(TRUE, TRUE, TRUE), ], "longer than")
  fc <- '{"type":"FeatureCollection","features":[{"type":"Feature","properties":{},"geometry":{"type":"Point","coordinates":[1,2]}},{"type":"Feature","properties":{},"geometry":{"type":"Point","coordinates":[3,4]}}]}'
  expect_error(tr_vector(c(fc, "POINT (5 6)")), "one geometry")
  if (requireNamespace("sf", quietly = TRUE)) {
    bb <- sf::st_bbox(c(xmin = -100, ymin = 18, xmax = -98, ymax = 20), crs = sf::st_crs(4326))
    expect_error(tr_raster(matrix(1:4, 2, 2), ext = bb, crs = "EPSG:3857"), "bbox's CRS")
  }
})

test_that("tr_clip(mask = TRUE) equals gdalwarp -cutline -crop_to_cutline via tr_warp", {
  r <- tr_raster(matrix(as.double(1:100), 10, 10, byrow = TRUE), ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10), crs = "EPSG:4326", nodata = -9999)
  poly <- tr_vector("POLYGON ((2 2, 8 2, 5 8, 2 2))", crs = "EPSG:4326")
  a <- tr_clip(r, poly, mask = TRUE)
  b <- tr_warp(r, cutline = poly, crop_to_cutline = TRUE)
  expect_identical(dim(a), dim(b))
  expect_equal(as.numeric(tr_bounds(a)), as.numeric(tr_bounds(b)))
  expect_equal(as.array(a), as.array(b))
  expect_identical(tr_read(a, unscale = FALSE), tr_read(b, unscale = FALSE))
})

test_that("tr_warp(cutline =) without crop_to_cutline keeps the grid and masks outside the polygon", {
  r <- tr_raster(matrix(10, 10, 10), ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10), crs = "EPSG:4326", nodata = -9999)
  poly <- tr_vector("POLYGON ((2 2, 8 2, 8 8, 2 8, 2 2))", crs = "EPSG:4326")
  w <- tr_warp(r, cutline = poly)
  expect_identical(dim(w), c(10L, 10L, 1L))
  v <- tr_read(w)
  expect_true(all(v[3:8, 3:8, 1] == 10))
  expect_true(all(is.na(v[1, , 1])))
  wc <- tr_warp(r, cutline = poly, crop_to_cutline = TRUE)
  expect_equal(as.numeric(tr_bounds(wc)), c(2, 2, 8, 8))
})

test_that("tr_write() dispatches to the raster and vector writers", {
  r <- tr_raster(matrix(1:4, 2, 2), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:4326")
  v <- tr_vector(data.frame(x = 1, y = 2, a = "p"), crs = "EPSG:4326")
  fr <- tempfile(fileext = ".tif"); fv <- tempfile(fileext = ".fgb")
  on.exit(unlink(c(fr, fv)), add = TRUE)
  tr_write(r, fr); tr_write(v, fv)
  expect_s3_class(tr_raster(fr), "terrio_rast")
  expect_s3_class(tr_vector(fv), "terrio_vect")
  fr2 <- tempfile(fileext = ".tif"); fv2 <- tempfile(fileext = ".fgb")
  on.exit(unlink(c(fr2, fv2)), add = TRUE)
  tr_write_raster(r, fr2); tr_write_vector(v, fv2)
  expect_equal(as.array(tr_raster(fr2)), as.array(tr_raster(fr)))
  expect_identical(as.data.frame(tr_vector(fv2))$a, "p")
  expect_error(tr_write(v, tempfile(fileext = ".fgb"), cog = TRUE), "unused argument")
})

warp_src <- function() {
  tr_raster(matrix(as.double(1:16), 4, 4, byrow = TRUE), ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:4326")
}

test_that("tr_warp resampling \"near\" is the default and \"nearest\" is the same method", {
  r <- warp_src()
  expect_identical(tr_read(tr_warp(r, res = 0.5)), tr_read(tr_warp(r, res = 0.5, resampling = "near")))
  expect_identical(tr_read(tr_warp(r, res = 0.5, resampling = "nearest")), tr_read(tr_warp(r, res = 0.5)))
})

test_that("tr_warp(src_nodata =) treats that value as missing", {
  r <- warp_src()
  w <- tr_warp(r, src_nodata = 6, dst_nodata = -1, res = 1)
  expect_identical(tr_info(w)$bands$nodata, -1)
  v <- tr_read(w)
  expect_true(anyNA(v))
  expect_false(any(v == 6, na.rm = TRUE))
  expect_no_error(tr_warp(r, src_nodata = NaN, res = 1))
})

test_that("tr_warp(dst_nodata =) fills pixels outside the source", {
  r <- warp_src()
  w <- tr_warp(r, ext = c(xmin = 0, ymin = 0, xmax = 8, ymax = 4), res = 1, dst_nodata = -7)
  expect_identical(tr_info(w)$bands$nodata, -7)
  expect_true(all(is.na(tr_read(w)[, 5:8, 1])))
})

test_that("tr_warp(datatype =) sets the output type", {
  w <- tr_warp(warp_src(), datatype = "Float32", res = 1)
  expect_identical(tr_info(w)$bands$data_type, "Float32")
})

test_that("tr_warp(error_threshold =) accepts an exact transformer", {
  r <- warp_src()
  a <- tr_warp(r, "EPSG:3857", error_threshold = 0)
  b <- tr_warp(r, "EPSG:3857")
  expect_identical(dim(a), dim(b))
  expect_error(tr_warp(r, error_threshold = "x"), "non-negative finite number")
  expect_error(tr_warp(r, error_threshold = -1), "non-negative finite number")
})

test_that("tr_warp(overview =) validates the selection", {
  r <- warp_src()
  expect_identical(dim(tr_warp(r, overview = "NONE", res = 1)), c(4L, 4L, 1L))
  expect_error(tr_warp(r, overview = "bogus"))
})

test_that("tr_warp(ext_crs =) reads ext in that CRS", {
  r <- warp_src()
  a <- tr_warp(r, "EPSG:4326", ext = c(xmin = 1, ymin = 1, xmax = 3, ymax = 3), ext_crs = "EPSG:4326", res = 1)
  expect_equal(as.numeric(tr_bounds(a)), c(1, 1, 3, 3))
  m <- unname(tr_transform_points(cbind(c(1, 3), c(1, 3)), src_crs = "EPSG:4326", dst_crs = "EPSG:3857"))
  b <- tr_warp(r, "EPSG:3857", ext = c(xmin = m[1, 1], ymin = m[1, 2], xmax = m[2, 1], ymax = m[2, 2]), res = 111319)
  c2 <- tr_warp(r, "EPSG:3857", ext = c(xmin = 1, ymin = 1, xmax = 3, ymax = 3), ext_crs = "EPSG:4326", res = 111319)
  expect_equal(as.numeric(tr_bounds(c2)), as.numeric(tr_bounds(b)), tolerance = 1e-6)
})

test_that("tr_warp(dst =) writes the result and returns it opened from the file", {
  r <- warp_src()
  f <- tempfile(fileext = ".tif")
  w <- tr_warp(r, res = 0.5, dst = f, compress = "DEFLATE", tile_size = 16L, options = c(PREDICTOR = "2"))
  expect_true(file.exists(f))
  expect_identical(dim(w), c(8L, 8L, 1L))
  expect_identical(tr_read(w), tr_read(tr_warp(r, res = 0.5)))
  f2 <- tempfile(fileext = ".tif")
  tr_warp(r, dst = f2, bigtiff = TRUE)
  expect_true(file.exists(f2))
})

test_that("tr_warp rejects VRT output without a path-backed source or with creation options, write options without dst, and duplicate options", {
  r <- warp_src()
  expect_error(tr_warp(r, dst = tempfile(fileext = ".vrt")), "path-backed")
  expect_error(tr_warp(r, dst = tempfile(), format = "VRT", options = c(A = "1")), "creation options")
  expect_error(tr_warp(r, compress = "DEFLATE"), "apply when `dst`")
  expect_error(tr_warp(r, dst = tempfile(fileext = ".tif"), options = c(A = "1", a = "2")), "duplicate")
})

test_that("tr_warp(cutline_all_touched = TRUE) and tr_clip(mask = TRUE, all_touched = TRUE) include touched cells", {
  r <- tr_raster(
    matrix(seq_len(16), 4, 4, byrow = TRUE),
    ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4),
    crs = "EPSG:4326"
  )
  # Small polygon inside the bottom row misses all pixel centers (y = 0.5)
  # but touches the cell.
  poly <- tr_vector("POLYGON ((0.1 0.1, 0.9 0.1, 0.9 0.4, 0.1 0.4, 0.1 0.1))", crs = "EPSG:4326")
  w_def <- tr_warp(r, cutline = poly, crop_to_cutline = TRUE, dst_nodata = -99)
  w_all <- tr_warp(r, cutline = poly, crop_to_cutline = TRUE, cutline_all_touched = TRUE, dst_nodata = -99)
  c_all <- tr_clip(r, poly, mask = TRUE, all_touched = TRUE)
  expect_gt(sum(tr_read(w_all) != -99, na.rm = TRUE), sum(tr_read(w_def) != -99, na.rm = TRUE))
  expect_identical(dim(c_all), dim(w_all))

  # gdalwarp -crop_to_cutline -wo CUTLINE_ALL_TOUCHED=YES (GDAL 3.13.3): 4 columns by 3 rows from
  # (0, 3) with 10 valid pixels; the grid is 2 columns by 1 row without the warp option.
  tri <- tr_vector("POLYGON ((0.6 0.6, 3.4 0.7, 1.7 2.6, 0.6 0.6))", crs = "EPSG:4326")
  t_all <- tr_warp(r, cutline = tri, crop_to_cutline = TRUE, cutline_all_touched = TRUE, dst_nodata = -99)
  expect_equal(dim(t_all)[1:2], c(3, 4))
  expect_equal(sum(tr_read(t_all) != -99, na.rm = TRUE), 10)
  expect_equal(unname(tr_bounds(t_all)[c("xmin", "ymax")]), c(0, 3))
  expect_identical(tr_bounds(tr_clip(r, tri, mask = TRUE, all_touched = TRUE)), tr_bounds(t_all))
})

test_that("tr_dem rejects color-relief flags for other products and treats NA as unset", {
  r <- tr_raster(
    matrix(seq_len(16), 4, 4, byrow = TRUE),
    ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4),
    crs = "EPSG:3857"
  )
  expect_error(tr_dem(r, "slope", alpha = TRUE), "color-relief")
  expect_error(tr_dem(r, "slope", exact_color_entry = TRUE), "color-relief")
  expect_error(tr_dem(r, "slope", nearest_color_entry = TRUE), "color-relief")
  expect_identical(
    tr_read(tr_dem(r, "slope", scale = NA_real_)),
    tr_read(tr_dem(r, "slope"))
  )
})

test_that("guards reject integer overflow, bad dst, wrong product flags, and non-scalar processing", {
  r <- tr_raster(
    matrix(seq_len(16), 4, 4, byrow = TRUE),
    ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4),
    crs = "EPSG:3857"
  )
  z <- tr_vector("POLYGON ((0 0, 4 0, 4 4, 0 4, 0 0))", crs = "EPSG:3857")
  expect_error(tr_warp(r, dst = tempfile(fileext = ".tif"), tile_size = 3e9), "tile_size")
  expect_error(tr_warp(r, dst = c("a.tif", "b.tif")), "dst")
  expect_error(tr_warp(r, dst = NA_character_), "dst")
  expect_error(tr_zonal_stats(z, r, decimal_places = 16L), "0 and 15")
  expect_error(tr_zonal_stats(z, r, decimal_places = 3e9), "0 and 15")
  expect_error(tr_zonal_stats(z, r, weight_band = 3e9), "weight_band")
  expect_error(tr_dem(r, c("slope", "aspect")), "processing")
  expect_error(tr_dem(r, "slope", combined = TRUE), "hillshade")
  expect_error(tr_dem(r, "hillshade", percent = TRUE), "slope")
  expect_error(tr_dem(r, "slope", trigonometric = TRUE), "aspect")
})

test_that("tr_warp and tr_dem refuse to overwrite existing dst unless overwrite = TRUE", {
  r <- tr_raster(
    matrix(seq_len(16), 4, 4, byrow = TRUE),
    ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4),
    crs = "EPSG:3857"
  )
  out <- tempfile(fileext = ".tif")
  on.exit(unlink(out), add = TRUE)
  tr_write(r, out)
  expect_error(tr_warp(r, dst = out), "overwrite = TRUE")
  expect_error(tr_dem(r, "slope", dst = out), "overwrite = TRUE")
  expect_no_error(tr_warp(r, dst = out, overwrite = TRUE))
  expect_no_error(tr_dem(r, "slope", dst = out, overwrite = TRUE))
})

test_that("tr_warp with dst streams path-backed rasters identically to in-memory warp", {
  src <- warp_src()
  src_file <- tempfile(fileext = ".tif")
  out_file <- tempfile(fileext = ".tif")
  cut_file <- tempfile(fileext = ".tif")
  names_file <- tempfile(fileext = ".tif")
  on.exit(unlink(c(src_file, out_file, cut_file, names_file)), add = TRUE)
  tr_write(src, src_file)

  r_lazy <- tr_raster(src_file)
  mem <- tr_warp(r_lazy, "EPSG:3857", resampling = "bilinear", dst_nodata = -9999)
  disk <- tr_warp(r_lazy, "EPSG:3857", resampling = "bilinear", dst_nodata = -9999, dst = out_file)

  expect_true(file.exists(out_file))
  expect_identical(dim(disk), dim(mem))
  expect_equal(as.numeric(tr_bounds(disk)), as.numeric(tr_bounds(mem)))
  expect_identical(tr_crs(disk), tr_crs(mem))
  expect_identical(tr_read(disk, unscale = FALSE), tr_read(mem, unscale = FALSE))
  expect_equal(tr_read(disk), tr_read(mem))

  # Metadata override drops source_path so names/CRS overrides are preserved.
  names(r_lazy) <- "elev"
  named <- tr_warp(r_lazy, "EPSG:3857", dst = names_file)
  expect_identical(names(named), "elev")

  # Cutline on a path-backed lazy raster stays on warp_lazy() for windowed reads.
  poly <- tr_vector("POLYGON ((1 1, 3 1, 3 3, 1 3, 1 1))", crs = "EPSG:4326")
  cut_mem <- tr_warp(tr_raster(src_file), cutline = poly, crop_to_cutline = TRUE)
  cut_disk <- tr_warp(tr_raster(src_file), cutline = poly, crop_to_cutline = TRUE, dst = cut_file)
  expect_identical(dim(cut_disk), dim(cut_mem))
  expect_equal(tr_read(cut_disk), tr_read(cut_mem))

  # In-place overwrite on a path-backed lazy raster requires overwrite = TRUE.
  expect_error(tr_warp(tr_raster(src_file), resampling = "bilinear", dst = src_file), "overwrite = TRUE")
  ow <- tr_warp(tr_raster(src_file), resampling = "bilinear", dst = src_file, overwrite = TRUE)
  expect_identical(dim(ow), dim(src))
  expect_equal(tr_read(ow), tr_read(src))

  # Warped VRT output works for a path-backed lazy raster.
  vrt_file <- tempfile(fileext = ".vrt")
  vrt_trim <- tempfile(fileext = ".txt")
  on.exit(unlink(c(vrt_file, vrt_trim)), add = TRUE)
  vrt <- tr_warp(tr_raster(src_file), "EPSG:3857", resampling = "bilinear", dst_nodata = -9999, dst = vrt_file)
  expect_true(file.exists(vrt_file))
  expect_identical(dim(vrt), dim(mem))
  expect_equal(tr_read(vrt), tr_read(mem))
  vrt2 <- tr_warp(tr_raster(src_file), "EPSG:3857", resampling = "bilinear", dst_nodata = -9999, dst = vrt_trim, format = " VRT ")
  expect_identical(dim(vrt2), dim(mem))
})

test_that("tr_warp and tr_clip keep metadata items, and copy_metadata = FALSE leaves them out", {
  skip_if_not_installed("jsonlite")
  f <- tempfile(fileext = ".tif")
  aux <- paste0(f, ".aux.xml")
  on.exit(unlink(c(f, aux)), add = TRUE)
  tr_write_raster(
    tr_raster(matrix(runif(100), 10, 10), ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10), crs = "EPSG:4326"), f
  )
  writeLines("<PAMDataset><Metadata><MDI key=\"SENSOR\">ETM</MDI></Metadata></PAMDataset>", aux)
  sensor <- function(x) {
    items <- tr_info(x)$metadata
    if (length(items)) items[items[, 1L] == "SENSOR", 2L] else character()
  }
  r <- tr_raster(f)
  expect_identical(sensor(r), "ETM")
  expect_identical(sensor(tr_warp(r, "EPSG:3857")), "ETM")
  expect_length(sensor(tr_warp(r, "EPSG:3857", copy_metadata = FALSE)), 0L)
  expect_error(tr_warp(r, copy_metadata = NA), "copy_metadata")
  expect_identical(sensor(tr_clip(r, c(xmin = 2, ymin = 2, xmax = 8, ymax = 8))), "ETM")
  poly <- tr_vector("POLYGON ((2 2, 8 2, 5 8, 2 2))", crs = "EPSG:4326")
  expect_identical(sensor(tr_clip(r, poly)), "ETM")
  expect_identical(sensor(tr_clip(r, poly, mask = TRUE)), "ETM")
})

test_that("tr_warp validates options early and exposes kernel_version, grid_invariant, alpha, and cutline guards", {
  r <- warp_src()
  # Cutline flags without cutline error loudly.
  expect_error(tr_warp(r, cutline_all_touched = TRUE), "cutline")
  expect_error(tr_warp(r, crop_to_cutline = TRUE), "cutline")

  # Invalid write_options fail before warping.
  expect_error(tr_warp(r, dst = tempfile(fileext = ".tif"), format = "NO_SUCH_FORMAT"), "NO_SUCH_FORMAT|unknown.*format|unsupported")

  # kernel_version accepts 3.12 and 3.13 and rejects others.
  w312 <- tr_warp(r, "EPSG:3857", resampling = "bilinear", kernel_version = "3.12")
  w313 <- tr_warp(r, "EPSG:3857", resampling = "bilinear", kernel_version = "3.13")
  expect_identical(dim(w312), dim(w313))
  expect_error(tr_warp(r, kernel_version = "2.0"), "3.12 or 3.13")

  # grid_invariant accepts TRUE, FALSE, and NULL.
  expect_identical(dim(tr_warp(r, "EPSG:3857", grid_invariant = TRUE)), dim(w313))
  expect_identical(dim(tr_warp(r, "EPSG:3857", grid_invariant = FALSE)), dim(w313))
  expect_identical(dim(tr_warp(r, "EPSG:3857", grid_invariant = NULL)), dim(w313))

  # dst_alpha = TRUE appends an alpha band.
  wa <- tr_warp(r, "EPSG:3857", dst_alpha = TRUE)
  expect_identical(dim(wa)[3L], 2L)
  # src_alpha = FALSE disables source alpha handling.
  expect_identical(dim(tr_warp(wa, "EPSG:3857", src_alpha = FALSE, dst_alpha = FALSE))[3L], 2L)
  # Numeric overflow / Inf are rejected cleanly.
  expect_error(tr_warp(r, src_alpha = 3e9), "non-negative integer")
  expect_error(tr_warp(r, dst_alpha = Inf), "non-negative integer")

  # transformer_options parses RPC options alongside coordinate-operation options.
  expect_identical(dim(tr_warp(r, "EPSG:3857", transformer_options = c(RPC_HEIGHT = "100"))), dim(w313))
  expect_error(tr_warp(r, "EPSG:3857", transformer_options = c(RPC_HEIGHT = "bad")), "RPC_HEIGHT")
  expect_error(tr_warp(r, "EPSG:3857", transformer_options = c(COORDINATE_OPERATION = "x")), "unsupported transformer option")

  # warp_options validates SOURCE_EXTRA, accepts SAMPLE_STEPS = ALL, and rejects unsupported keys/values.
  expect_identical(dim(tr_warp(r, "EPSG:3857", warp_options = c(SOURCE_EXTRA = "1", SAMPLE_STEPS = "ALL"))), dim(w313))
  expect_error(tr_warp(r, warp_options = c(SOURCE_EXTRA = "bad")), "SOURCE_EXTRA")
  expect_error(tr_warp(r, warp_options = c(CUTLINE_ALL_TOUCHED = "TRUE")), "unsupported warp option")
  expect_error(tr_warp(r, warp_options = c(SAMPLE_STEPS = "5")), "only accepts")

  # Explicit non-VRT format or creation options with a .vrt destination are rejected.
  expect_error(tr_warp(r, dst = tempfile(fileext = ".vrt"), format = "GTiff"), "format")
  expect_error(tr_warp(r, dst = tempfile(fileext = ".vrt"), compress = "DEFLATE"), "creation options")
  expect_error(tr_warp(r, dst = tempfile(fileext = ".vrt"), tile_size = 16L), "creation options")

  # init warps onto an initial raster, writes to dst, rejects mismatched grids/CRS, and rejects VRT output.
  init_r <- tr_raster(matrix(-1, dim(w313)[1L], dim(w313)[2L]), ext = tr_bounds(w313), crs = "EPSG:3857")
  wi <- tr_warp(r, "EPSG:3857", init = init_r)
  expect_identical(dim(wi), dim(init_r))
  init_dst <- tempfile(fileext = ".tif")
  on.exit(unlink(init_dst), add = TRUE)
  wi_disk <- tr_warp(r, "EPSG:3857", init = init_r, dst = init_dst)
  expect_true(file.exists(init_dst))
  expect_equal(tr_read(wi_disk), tr_read(wi))
  bad_init <- tr_raster(matrix(-1, dim(w313)[2L], dim(w313)[1L]), ext = c(xmin = 0, ymin = 0, xmax = 1, ymax = 1), crs = "EPSG:3857")
  expect_error(tr_warp(r, "EPSG:3857", init = bad_init), "output grid")
  bad_crs_init <- tr_raster(matrix(-1, dim(w313)[1L], dim(w313)[2L]), ext = tr_bounds(w313), crs = "EPSG:4326")
  expect_error(tr_warp(r, "EPSG:3857", init = bad_crs_init), "output grid")
  expect_error(tr_warp(r, dst = tempfile(fileext = ".vrt"), init = init_r), "init")
})

test_that("logical flags reject non-boolean values and dependent options error without prerequisites", {
  r <- tr_raster(
    matrix(seq_len(16), 4, 4, byrow = TRUE),
    ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4),
    crs = "EPSG:4326"
  )
  poly <- tr_vector("POLYGON ((1 1, 3 1, 3 3, 1 3, 1 1))", crs = "EPSG:4326")

  for (bad in list(NULL, 1, 0, NA, c(TRUE, FALSE), "TRUE")) {
    expect_error(tr_clip(r, poly, mask = bad), "TRUE.*FALSE")
    expect_error(tr_clip(r, poly, mask = TRUE, all_touched = bad), "TRUE.*FALSE")
    expect_error(tr_warp(r, "EPSG:3857", res = 10000, target_aligned_pixels = bad), "TRUE.*FALSE")
    expect_error(tr_dem(r, "slope", compute_edges = bad), "TRUE.*FALSE")
    expect_error(tr_zonal_stats(poly, r, all_touched = bad), "TRUE.*FALSE")
    expect_error(tr_zonal_stats(poly, r, fractional = bad), "TRUE.*FALSE")
    expect_error(tr_contour(r, interval = 2, polygons = bad), "TRUE.*FALSE")
    expect_error(tr_rasterize(poly, burn = 1, res = 1, all_touched = bad), "TRUE.*FALSE")
  }

  expect_error(tr_clip(r, poly, all_touched = TRUE), "mask = TRUE")
  expect_error(tr_warp(r, "EPSG:3857", target_aligned_pixels = TRUE), "requires `res`")
  expect_error(tr_rasterize(poly, burn = 1, size = c(width = 4L, height = 4L), target_aligned_pixels = TRUE), "requires `res`")
})

test_that("remaining R functions reject non-boolean logical flags", {
  r <- tr_raster(
    matrix(seq_len(16), 4, 4, byrow = TRUE),
    ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4),
    crs = "EPSG:4326"
  )
  poly <- tr_vector("POLYGON ((1 1, 3 1, 3 3, 1 3, 1 1))", crs = "EPSG:4326")
  tf <- tempfile(fileext = ".tif")
  fgb <- tempfile(fileext = ".fgb")
  on.exit(unlink(c(tf, fgb)), add = TRUE)
  tr_write(r, tf)
  tr_write(poly, fgb)
  raw_tif <- tr_to_bytes(r, "a.tif")

  for (bad in list(NULL, 1, 0, NA, c(TRUE, FALSE), "TRUE")) {
    expect_error(tr_raster(tf, lazy = bad), "`lazy` must be `TRUE` or `FALSE`")
    expect_error(tr_raster(r, lazy = bad), "`lazy` must be `TRUE` or `FALSE`")
    expect_error(tr_open_bytes(raw_tif, "a.tif", lazy = bad), "`lazy` must be `TRUE` or `FALSE`")
    expect_error(tr_read(r, unscale = bad), "`unscale` must be `TRUE` or `FALSE`")
    expect_error(as.data.frame(r, unscale = bad), "`unscale` must be `TRUE` or `FALSE`")
    expect_error(as.data.frame(r, optional = bad), "`optional` must be `TRUE` or `FALSE`")
    expect_error(as.data.frame(poly, optional = bad), "`optional` must be `TRUE` or `FALSE`")
    expect_error(r[1, 1, drop = bad], "`drop` must be `TRUE` or `FALSE`")
    expect_error(poly[1, drop = bad], "`drop` must be `TRUE` or `FALSE`")
    expect_error(tr_read_window(r, 1, 1, 2, 2, unscale = bad), "`unscale` must be `TRUE` or `FALSE`")
    expect_error(tr_info(r, stats = bad), "`stats` must be `TRUE` or `FALSE`")
    expect_error(tr_info(poly, stats = bad), "`stats` must be `TRUE` or `FALSE`")
    expect_error(tr_write(r, tempfile(fileext = ".tif"), cog = bad), "`cog` must be `TRUE` or `FALSE`")
    expect_error(tr_write(r, tf, overwrite = bad), "`overwrite` must be `TRUE` or `FALSE`")
    expect_error(tr_write(poly, tempfile(fileext = ".gpkg"), all_layers = bad), "`all_layers` must be `TRUE` or `FALSE`")
    expect_error(tr_write(poly, fgb, overwrite = bad), "`overwrite` must be `TRUE` or `FALSE`")
    expect_error(tr_to_bytes(r, "a.tif", cog = bad), "`cog` must be `TRUE` or `FALSE`")
    expect_error(tr_to_bytes(poly, "a.gpkg", all_layers = bad), "`all_layers` must be `TRUE` or `FALSE`")
    expect_error(tr_validate_cog(raw_tif, strict = bad), "`strict` must be `TRUE` or `FALSE`")
    expect_error(tr_drivers(available = bad), "`available` must be `TRUE` or `FALSE`")
    expect_error(tr_sample(r, cbind(1, 1), unscale = bad), "`unscale` must be `TRUE` or `FALSE`")
    expect_error(tr_sample(r, cbind(1, 1), bind = bad), "`bind` must be `TRUE` or `FALSE`")
    expect_error(tr_interpolate_na(r, nan_missing = bad), "`nan_missing` must be `TRUE` or `FALSE`")
    expect_error(tr_warp(r, overwrite = bad), "`overwrite` must be `TRUE` or `FALSE`")
    expect_error(tr_dem(r, "slope", overwrite = bad), "`overwrite` must be `TRUE` or `FALSE`")
  }
  zdir <- tempfile(fileext = ".zarr")
  on.exit(unlink(zdir, recursive = TRUE), add = TRUE)
  tr_write(r, zdir)
  md <- tr_multidim(zdir)
  arr <- md[[tr_arrays(md)[1L]]]
  expect_error(aperm(arr, resize = NULL), "`resize` must be `TRUE` or `FALSE`")
  expect_error(tr_read(arr, unscale = 1), "`unscale` must be `TRUE` or `FALSE`")
})

test_that("tr_zonal_stats and tr_sample refuse multi-layer inputs unless layer is specified", {
  r <- tr_raster(
    matrix(seq_len(16), 4, 4, byrow = TRUE),
    ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4),
    crs = "EPSG:4326"
  )
  kml <- tempfile(fileext = ".kml")
  on.exit(unlink(kml), add = TRUE)
  writeLines(c(
    '<?xml version="1.0" encoding="UTF-8"?>',
    '<kml xmlns="http://www.opengis.net/kml/2.2"><Document>',
    '  <Folder><name>a</name><Placemark><name>pa</name><Polygon><outerBoundaryIs><LinearRing><coordinates>0,0 2,0 2,2 0,2 0,0</coordinates></LinearRing></outerBoundaryIs></Polygon></Placemark></Folder>',
    '  <Folder><name>b</name><Placemark><name>pb</name><Polygon><outerBoundaryIs><LinearRing><coordinates>2,2 4,2 4,4 2,4 2,2</coordinates></LinearRing></outerBoundaryIs></Polygon></Placemark></Folder>',
    '</Document></kml>'
  ), kml)

  expect_error(tr_zonal_stats(kml, r, stats = "mean"), "2 layers")
  expect_error(tr_sample(r, kml), "2 layers")

  v_all <- tr_vector(kml)
  expect_error(tr_zonal_stats(v_all, r, stats = "mean"), "2 layers")
  expect_error(tr_zonal_stats(tr_vector(v_all, layer = " "), r, stats = "mean"), "2 layers")
  expect_error(tr_sample(r, v_all), "2 layers")
  expect_error(tr_sample(r, tr_vector(v_all, layer = " ")), "2 layers")

  v_reset <- tr_vector(tr_vector(v_all, layer = "b"), layer = " ")
  expect_error(tr_zonal_stats(v_reset, r, stats = "mean"), "2 layers")
  expect_error(tr_sample(r, v_reset), "2 layers")

  v_filtered_reset <- tr_vector(tr_vector(kml, layer = "b"), layer = " ")
  expect_error(tr_zonal_stats(v_filtered_reset, r, stats = "mean"), "2 layers")
  expect_error(tr_sample(r, v_filtered_reset), "2 layers")

  kml_gone <- tempfile(fileext = ".kml")
  file.copy(kml, kml_gone)
  v_gone <- tr_vector(kml_gone, layer = "b")
  unlink(kml_gone)
  expect_error(tr_vector(v_gone, layer = " "), "Can't reopen")

  rds_reset <- tempfile(fileext = ".rds")
  rds_filtered <- tempfile(fileext = ".rds")
  on.exit(unlink(c(rds_reset, rds_filtered)), add = TRUE)
  saveRDS(v_filtered_reset, rds_reset)
  v_reset_rds <- readRDS(rds_reset)
  expect_error(tr_zonal_stats(v_reset_rds, r, stats = "mean"), "2 layers")
  saveRDS(tr_vector(kml, layer = "b"), rds_filtered)
  expect_identical(tr_zonal_stats(readRDS(rds_filtered), r, stats = "mean")$Name, "pb")

  if (requireNamespace("sf", quietly = TRUE)) {
    gpkg_ws <- tempfile(fileext = ".gpkg")
    on.exit(unlink(gpkg_ws), add = TRUE)
    p1 <- sf::st_sf(
      Name = "p_ws",
      geometry = sf::st_sfc(sf::st_polygon(list(rbind(c(0, 0), c(2, 0), c(2, 2), c(0, 2), c(0, 0)))), crs = 4326)
    )
    p2 <- sf::st_sf(
      Name = "pb",
      geometry = sf::st_sfc(sf::st_polygon(list(rbind(c(2, 2), c(4, 2), c(4, 4), c(2, 4), c(2, 2)))), crs = 4326)
    )
    sf::st_write(p1, gpkg_ws, layer = " ", quiet = TRUE)
    sf::st_write(p2, gpkg_ws, layer = "b", append = TRUE, quiet = TRUE)
    v_ws <- tr_vector(tr_vector(gpkg_ws, layer = "b"), layer = " ")
    expect_identical(tr_zonal_stats(v_ws, r, stats = "mean")$Name, "p_ws")
  }

  zs_b <- tr_zonal_stats(kml, r, stats = "mean", layer = "b")
  expect_identical(zs_b$Name, "pb")
  expect_identical(tr_zonal_stats(kml, r, stats = "mean", layer = " B ")$Name, "pb")
  zs_pre <- tr_zonal_stats(tr_vector(kml, layer = "b"), r, stats = "mean")
  expect_identical(zs_pre$Name, "pb")
  zs_switched <- tr_zonal_stats(tr_vector(v_all, layer = "b"), r, stats = "mean")
  expect_identical(zs_switched$Name, "pb")

  sp_b <- tr_sample(r, kml, bind = TRUE, layer = "b")
  expect_identical(sp_b$Name, "pb")
  expect_identical(tr_sample(r, kml, bind = TRUE, layer = " B ")$Name, "pb")
  sp_pre <- tr_sample(r, tr_vector(kml, layer = "b"), bind = TRUE)
  expect_identical(sp_pre$Name, "pb")
  sp_switched <- tr_sample(r, tr_vector(v_all, layer = "b"), bind = TRUE)
  expect_identical(sp_switched$Name, "pb")

  for (bad_lyr in list(c("a", "b"), "", " ", NA_character_, 1)) {
    expect_error(tr_zonal_stats(kml, r, layer = bad_lyr), "`layer` must be")
    expect_error(tr_sample(r, kml, layer = bad_lyr), "`layer` must be")
  }
  expect_error(tr_sample(r, cbind(0.5, 0.5), layer = "a"), "vector dataset")
})

test_that("tr_rasterize refuses multi-layer inputs unless layer is specified", {
  kml <- tempfile(fileext = ".kml")
  on.exit(unlink(kml), add = TRUE)
  writeLines(c(
    '<?xml version="1.0" encoding="UTF-8"?>',
    '<kml xmlns="http://www.opengis.net/kml/2.2"><Document>',
    '  <Folder><name>a</name><Placemark><Polygon><outerBoundaryIs><LinearRing><coordinates>0,0 2,0 2,2 0,2 0,0</coordinates></LinearRing></outerBoundaryIs></Polygon></Placemark></Folder>',
    '  <Folder><name>b</name><Placemark><Polygon><outerBoundaryIs><LinearRing><coordinates>2,2 4,2 4,4 2,4 2,2</coordinates></LinearRing></outerBoundaryIs></Polygon></Placemark></Folder>',
    '</Document></kml>'
  ), kml)

  expect_error(tr_rasterize(kml, burn = 1, res = 1, ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4)), "2 layers")
  r_b <- tr_rasterize(kml, burn = 2, res = 1, ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), layer = "b")
  expect_equal(max(tr_read(r_b), na.rm = TRUE), 2)

  r_explicit <- tr_rasterize(tr_vector(kml, layer = "b"), burn = 3, res = 1, ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4))
  expect_equal(max(tr_read(r_explicit), na.rm = TRUE), 3)

  v_all <- tr_vector(kml)
  expect_error(tr_rasterize(tr_vector(v_all, layer = " "), burn = 1, res = 1, ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4)), "2 layers")
  expect_error(tr_rasterize(tr_vector(kml, layer = " "), burn = 1, res = 1, ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4)), "2 layers")
  v_switched <- tr_vector(v_all, layer = "b")
  expect_identical(tr_list_layers(v_switched), c("a", "b"))
  r_switched <- tr_rasterize(v_switched, burn = 5, res = 1, ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4))
  expect_equal(max(tr_read(r_switched), na.rm = TRUE), 5)
  expect_error(
    tr_rasterize(tr_vector(v_switched, layer = " "), burn = 1, res = 1, ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4)),
    "2 layers"
  )
  expect_error(
    tr_rasterize(tr_vector(tr_vector(kml, layer = "b"), layer = " "), burn = 1, res = 1, ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4)),
    "2 layers"
  )

  r_both <- tr_rasterize(kml, burn = 4, res = 1, ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), layer = c("a", "b"))
  expect_equal(sum(tr_read(r_both) == 4, na.rm = TRUE), 8L)

  # Selected layer CRS is used for sf::st_bbox() validation rather than the active layer's CRS
  if (requireNamespace("sf", quietly = TRUE)) {
    gpkg <- tempfile(fileext = ".gpkg")
    on.exit(unlink(gpkg), add = TRUE)
    p1 <- sf::st_sf(id = 1L, geometry = sf::st_sfc(sf::st_polygon(list(rbind(c(0, 0), c(2, 0), c(2, 2), c(0, 2), c(0, 0)))), crs = 4326))
    p2 <- sf::st_sf(id = 2L, geometry = sf::st_sfc(sf::st_polygon(list(rbind(c(0, 0), c(2000, 0), c(2000, 2000), c(0, 2000), c(0, 0)))), crs = 3857))
    sf::st_write(p1, gpkg, layer = "wgs84", quiet = TRUE)
    sf::st_write(p2, gpkg, layer = "merc", append = TRUE, quiet = TRUE)
    v_multi <- tr_vector(gpkg)
    bb_3857 <- sf::st_bbox(c(xmin = 0, ymin = 0, xmax = 2000, ymax = 2000), crs = sf::st_crs(3857))
    r_merc <- tr_rasterize(v_multi, burn = 7, res = 500, ext = bb_3857, layer = "merc")
    expect_equal(max(tr_read(r_merc), na.rm = TRUE), 7)
    bb_4326 <- sf::st_bbox(c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = sf::st_crs(4326))
    expect_error(tr_rasterize(v_multi, burn = 7, res = 500, ext = bb_4326, layer = "merc"), "CRS")
  }
})

test_that("creation_options and options accept named lists, named vectors, and KEY=VALUE strings", {
  r <- tr_raster(
    matrix(seq_len(16), 4, 4, byrow = TRUE),
    ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4),
    crs = "EPSG:3857"
  )
  tf1 <- tempfile(fileext = ".tif")
  tf2 <- tempfile(fileext = ".tif")
  tf3 <- tempfile(fileext = ".tif")
  tf4 <- tempfile(fileext = ".tif")
  on.exit(unlink(c(tf1, tf2, tf3, tf4)), add = TRUE)

  tr_write(r, tf1, creation_options = list(COMPRESS = "DEFLATE", TILED = "YES"))
  expect_true(file.exists(tf1))
  expect_gt(length(tr_to_bytes(r, creation_options = list(COMPRESS = "DEFLATE"))), 0L)

  tr_warp(r, dst = tf2, options = c("COMPRESS=DEFLATE", "TILED=YES"), transformer_options = "RPC_HEIGHT=100", warp_options = list(SOURCE_EXTRA = 1))
  expect_true(file.exists(tf2))

  tr_dem(r, "slope", dst = tf3, options = list(COMPRESS = "DEFLATE"))
  tr_dem(r, "slope", dst = tf4, options = "COMPRESS=DEFLATE")
  expect_identical(tr_read(tr_raster(tf3)), tr_read(tr_raster(tf4)))
})

test_that("tr_warp and tr_dem warn before computing when in-memory output exceeds memory limit", {
  r <- tr_raster(
    matrix(seq_len(16), 4, 4, byrow = TRUE),
    ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4),
    crs = "EPSG:3857"
  )

  # Default 2 GiB threshold aborts under warn = 2 before allocating > 3 GiB
  old_warn <- getOption("warn")
  on.exit(options(warn = old_warn), add = TRUE)
  options(warn = 2L)
  expect_error(
    tr_warp(r, size = c(width = 20000L, height = 20000L), datatype = "Float64"),
    "GiB in memory without `dst`"
  )
  options(warn = old_warn)

  # End-to-end threshold check via option; dst = path suppresses warning; invalid opts error before warning
  old_limit <- getOption("terrio.warn_memory_bytes")
  on.exit(options(terrio.warn_memory_bytes = old_limit), add = TRUE)
  options(terrio.warn_memory_bytes = 32)
  expect_warning(tr_warp(r, "EPSG:3857"), "pass `dst =")
  expect_warning(tr_dem(r, "slope"), "pass `dst =")

  # Exact threshold boundaries: 4x4 Float64 = 128 B, 4x4 slope Float32 = 64 B, 4x4 hillshade U8 = 16 B
  options(terrio.warn_memory_bytes = 128)
  expect_no_warning(tr_warp(r, "EPSG:3857", size = c(width = 4L, height = 4L), datatype = "Float64"))
  options(terrio.warn_memory_bytes = 127)
  expect_warning(tr_warp(r, "EPSG:3857", size = c(width = 4L, height = 4L), datatype = "Float64"), "pass `dst =")

  options(terrio.warn_memory_bytes = 64)
  expect_no_warning(tr_dem(r, "slope"))
  options(terrio.warn_memory_bytes = 63)
  expect_warning(tr_dem(r, "slope"), "pass `dst =")

  options(terrio.warn_memory_bytes = 16)
  expect_no_warning(tr_dem(r, "hillshade"))
  options(terrio.warn_memory_bytes = 15)
  expect_warning(tr_dem(r, "hillshade"), "pass `dst =")
  poly_clip <- tr_vector("POLYGON ((0 0, 4 0, 4 4, 0 4, 0 0))", crs = "EPSG:3857")
  expect_warning(tr_clip(r, poly_clip, mask = TRUE), "tr_clip\\(mask = TRUE\\).*tr_warp\\(")

  # Terrain-only options like z = 0 do not fail in-memory color-relief planning
  cf <- tempfile(fileext = ".txt")
  on.exit(unlink(cf), add = TRUE)
  writeLines(c("1 0 0 0", "16 255 255 255"), cf)
  expect_warning(tr_dem(r, "color-relief", color_file = cf, z = 0), "pass `dst =")

  dst_w <- tempfile(fileext = ".tif")
  dst_d <- tempfile(fileext = ".tif")
  on.exit(unlink(c(dst_w, dst_d)), add = TRUE)
  expect_no_warning(tr_warp(r, "EPSG:3857", dst = dst_w))
  expect_no_warning(tr_dem(r, "slope", dst = dst_d))

  # Invalid options (including dst-only options) error before emitting the memory warning
  options(warn = 2L)
  expect_error(tr_warp(r, format = "GTiff"), "apply when `dst` is given")
  expect_error(tr_dem(r, "slope", format = "GTiff"), "apply when `dst` is given")
  expect_error(tr_dem(r, "slope", max_memory_mib = 64), "applies when `dst` is given")
  expect_error(tr_dem(r, "slope", alpha = TRUE), "color-relief")
  expect_error(tr_dem(r, "slope", band = 2L), "band #2")
  options(warn = old_warn)
})

test_that("tr_transform_points transforms 3D coordinates, epochs, and operation policy flags", {
  # 3D geographic (EPSG:4979) <-> geocentric (EPSG:4978) across all supported input shapes
  llh <- c(x = 0, y = 0, z = 1000)
  ecef <- tr_transform_points(llh, "EPSG:4979", "EPSG:4978")
  expect_equal(as.numeric(ecef), c(6378137 + 1000, 0, 0), tolerance = 1e-6)
  back <- tr_transform_points(ecef[1L, ], "EPSG:4978", "EPSG:4979")
  expect_equal(as.numeric(back), c(0, 0, 1000), tolerance = 1e-6)

  df3 <- data.frame(id = 1L, z = 1000, y = 0, x = 0, stringsAsFactors = FALSE)
  df_ecef <- tr_transform_points(df3, "EPSG:4979", "EPSG:4978")
  expect_identical(names(df_ecef), c("id", "z", "y", "x"))
  expect_identical(df_ecef$id, 1L)
  expect_equal(c(df_ecef$x, df_ecef$y, df_ecef$z), c(6378137 + 1000, 0, 0), tolerance = 1e-6)

  mat_named <- matrix(c(1000, 0, 0), nrow = 1L, dimnames = list(NULL, c("z", "y", "x")))
  mat_ecef <- tr_transform_points(mat_named, "EPSG:4979", "EPSG:4978")
  expect_identical(colnames(mat_ecef), c("z", "y", "x"))
  expect_equal(as.numeric(mat_ecef[1L, c("x", "y", "z")]), c(6378137 + 1000, 0, 0), tolerance = 1e-6)

  mat_unnamed <- matrix(c(0, 0, 1000), nrow = 1L)
  mat_u_ecef <- tr_transform_points(mat_unnamed, "EPSG:4979", "EPSG:4978")
  expect_identical(colnames(mat_u_ecef), c("x", "y", "z"))
  expect_equal(as.numeric(mat_u_ecef), c(6378137 + 1000, 0, 0), tolerance = 1e-6)

  # Dynamic CRS coordinate epochs (ITRF2014 -> GDA2020)
  p2000 <- tr_transform_points(c(x = 135, y = -25, z = 0), "EPSG:9000", "EPSG:7844", src_epoch = 2000)
  p2020 <- tr_transform_points(c(x = 135, y = -25, z = 0), "EPSG:9000", "EPSG:7844", src_epoch = 2020)
  expect_gt(abs(p2000[1L, "y"] - p2020[1L, "y"]), 1e-6)

  # promote_to_3d lifts 2D CRSs so geoid/ellipsoid height shifts apply
  p_flat <- tr_transform_points(c(x = 8, y = 47, z = 100), "EPSG:4258", "EPSG:4326", promote_to_3d = FALSE)
  p_3d <- tr_transform_points(c(x = 8, y = 47, z = 100), "EPSG:4258", "EPSG:4326", promote_to_3d = TRUE)
  expect_equal(unname(p_flat[1L, "z"]), 100)
  expect_equal(unname(p_3d[1L, "z"]), 100, tolerance = 5)

  # allow_ballpark = FALSE refuses ballpark-only datum shifts (constructor-time and per-point)
  expect_error(tr_transform_points(c(x = 110, y = 35), "EPSG:4610", "EPSG:4326", allow_ballpark = FALSE))
  # Per-point vertical ballpark and ONLY_BEST refusals propagate as errors rather than returning NA
  expect_error(tr_transform_points(c(x = 0, y = 0, z = 100), "EPSG:4326+5703", "EPSG:4979", allow_ballpark = FALSE), "ALLOW_BALLPARK")
  expect_error(tr_transform_points(c(x = 0, y = 0, z = 100), "EPSG:4326+5703", "EPSG:4979", only_best = TRUE), "ONLY_BEST")
  expect_error(tr_transform_points(c(x = 0, y = 0), "EPSG:4326", "EPSG:3857", only_best = "yes"), "TRUE.*FALSE")
  expect_error(tr_transform_points(c(x = 0, y = 0), "EPSG:4326", "EPSG:3857", src_epoch = "2020"), "epoch")

  # Zero-row inputs preserve Z column/shape, NA height keeps 2D x/y, and non-numeric data.frame z is kept verbatim
  df0 <- data.frame(x = numeric(), y = numeric(), z = numeric())
  expect_identical(names(tr_transform_points(df0, "EPSG:4326", "EPSG:3857")), c("x", "y", "z"))
  m0_named <- matrix(numeric(), nrow = 0L, ncol = 3L, dimnames = list(NULL, c("x", "y", "z")))
  expect_identical(colnames(tr_transform_points(m0_named, "EPSG:4326", "EPSG:3857")), c("x", "y", "z"))
  m0_unnamed <- matrix(numeric(), nrow = 0L, ncol = 3L)
  expect_identical(colnames(tr_transform_points(m0_unnamed, "EPSG:4326", "EPSG:3857")), c("x", "y", "z"))

  na_z <- tr_transform_points(c(x = 0, y = 0, z = NA_real_), "EPSG:4326", "EPSG:3857")
  expect_equal(as.numeric(na_z[1L, c("x", "y")]), c(0, 0))
  expect_true(is.na(na_z[1L, "z"]))
  na_z_geo <- tr_transform_points(c(x = -120, y = 38, z = NA_real_), "EPSG:4267", "EPSG:4326")
  expect_true(all(is.finite(na_z_geo[1L, c("x", "y")])))
  expect_true(is.na(na_z_geo[1L, "z"]))
  na_z_ecef <- tr_transform_points(c(x = 0, y = 0, z = NA_real_), "EPSG:4979", "EPSG:4978")
  expect_true(all(is.na(na_z_ecef)))

  df_attr_z <- data.frame(x = 0, y = 0, z = "zone_a", stringsAsFactors = FALSE)
  out_attr_z <- tr_transform_points(df_attr_z, "EPSG:4326", "EPSG:3857")
  expect_identical(out_attr_z$z, "zone_a")
})

test_that("tr_dem() without dst streams lazy multi-band GeoTIFFs by strip and matches eager outputs", {
  b1 <- matrix(as.double(seq_len(64)), 8, 8, byrow = TRUE)
  b2 <- matrix(as.double(rev(seq_len(64)) * 2), 8, 8, byrow = TRUE)
  arr <- array(c(as.double(b1), as.double(b2)), dim = c(8L, 8L, 2L))
  eager <- tr_raster(arr, ext = c(xmin = 0, ymin = 0, xmax = 240, ymax = 240), crs = "EPSG:3857")
  tf <- tempfile(fileext = ".tif")
  cf <- tempfile(fileext = ".txt")
  on.exit(unlink(c(tf, cf)), add = TRUE)
  tr_write(eager, tf)
  lazy <- tr_raster(tf, lazy = TRUE)

  expect_equal(tr_read(tr_dem(lazy, "slope", band = 2L)), tr_read(tr_dem(eager, "slope", band = 2L)))

  writeLines(c("2 0 0 255", "128 255 255 0"), cf)
  expect_equal(
    tr_read(tr_dem(lazy, "color-relief", color_file = cf, band = 2L)),
    tr_read(tr_dem(eager, "color-relief", color_file = cf, band = 2L))
  )
})

test_that("`$` accesses vector attribute columns and raster bands, and matrix attrs are rejected", {
  v <- tr_vector(
    c("POINT (1 1)", "POINT (3 3)"),
    attrs = data.frame(id = c(10L, 20L), label = c("a", "b"), handle = c("h1", "h2"), stringsAsFactors = FALSE),
    crs = "EPSG:3857"
  )
  expect_identical(v$id, c(10L, 20L))
  expect_identical(v$label, c("a", "b"))
  expect_identical(v$handle, c("h1", "h2"))
  expect_null(v$i)
  expect_null(v$does_not_exist)

  r <- tr_raster(
    array(as.double(1:8), dim = c(2L, 2L, 2L)),
    ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4),
    crs = "EPSG:3857",
    names = c("red", "path")
  )
  p_band <- r$path
  expect_s3_class(p_band, "terrio_rast")
  expect_identical(names(p_band), "path")
  expect_equal(as.numeric(tr_read(p_band)), c(5, 6, 7, 8))
  expect_null(r$re)
  expect_null(r$missing_band)

  poly <- tr_vector("POLYGON ((0 0, 4 0, 4 4, 0 4, 0 0))", crs = "EPSG:3857")
  zs <- tr_zonal_stats(poly, r$red, stats = "mean")
  expect_equal(zs$raster1_b1_mean, 2.5)

  df_mat <- data.frame(id = 1:2)
  df_mat$m <- matrix(1:4, nrow = 2L)
  expect_error(
    tr_vector(c("POINT (0 0)", "POINT (1 1)"), attrs = df_mat, crs = "EPSG:4326"),
    "matrix/array"
  )
})

test_that("tr_assign_crs() preserves per-layer CRS overrides across layers and readRDS()", {
  kml <- tempfile(fileext = ".kml")
  rds <- tempfile(fileext = ".rds")
  on.exit(unlink(c(kml, rds)), add = TRUE)
  writeLines(c(
    '<?xml version="1.0" encoding="UTF-8"?>',
    '<kml xmlns="http://www.opengis.net/kml/2.2"><Document>',
    '<Folder><name>layer_a</name><Placemark><name>a</name><Point><coordinates>0,0</coordinates></Point></Placemark></Folder>',
    '<Folder><name>layer_b</name><Placemark><name>b</name><Point><coordinates>1,1</coordinates></Point></Placemark></Folder>',
    '</Document></kml>'
  ), kml)

  v <- tr_vector(kml)
  v <- tr_assign_crs(v, "EPSG:32615")
  vb <- tr_vector(v, layer = "layer_b")
  vb <- tr_assign_crs(vb, "EPSG:32616")

  saveRDS(vb, rds)
  vb_back <- readRDS(rds)
  expect_identical(tr_crs(vb_back)$epsg, 32616L)
  expect_identical(tr_crs(tr_vector(vb_back, layer = "layer_a"))$epsg, 32615L)
})

test_that("every function taking `ext` rejects unnamed numeric and inverted extents", {
  cases <- list(
    list(ext = c(0, 0, 2, 2), pattern = "Numeric extents must be named"),
    list(ext = c(a = 0, b = 0, c = 2, d = 2), pattern = "Numeric extents must be named"),
    list(ext = c(xmin = 2, ymin = 0, xmax = 0, ymax = 2), pattern = "Invalid extent"),
    list(ext = c(xmin = 0, ymin = 2, xmax = 2, ymax = 0), pattern = "Invalid extent")
  )

  r <- tr_raster(matrix(1:4, 2, 2), ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:3857")
  v <- tr_vector("POLYGON ((0 0, 2 0, 2 2, 0 2, 0 0))", crs = "EPSG:3857")
  fgb <- tempfile(fileext = ".fgb")
  on.exit(unlink(fgb), add = TRUE)
  tr_write(v, fgb)
  raw_fgb <- readBin(fgb, "raw", file.info(fgb)$size)

  for (tc in cases) {
    expect_error(tr_raster(matrix(1:4, 2, 2), ext = tc$ext), tc$pattern)
    expect_error(tr_rasterize(v, burn = 1, res = 1, ext = tc$ext), tc$pattern)
    expect_error(tr_warp(r, dst_crs = "EPSG:3857", res = 1, ext = tc$ext), tc$pattern)
    expect_error(tr_clip(r, tc$ext), tc$pattern)
    expect_error(tr_vector(fgb, ext = tc$ext), tc$pattern)
    expect_error(tr_vector(raw_fgb, name = "mem.fgb", ext = tc$ext), tc$pattern)
    expect_error(tr_bounds(tc$ext), tc$pattern)
  }
})
