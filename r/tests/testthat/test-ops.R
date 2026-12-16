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
  r <- tr_rast(m, ext = c(xmin = -100, ymin = 18, xmax = -98, ymax = 20), crs = "EPSG:4326", names = "field")

  rw <- tr_warp(r, "EPSG:3857", resampling = "bilinear")
  expect_identical(tr_crs(rw)$epsg, 3857L)

  corners_3857 <- unname(tr_transform_points(cbind(c(-100, -98), c(18, 20)), src_crs = "EPSG:4326", dst_crs = "EPSG:3857"))
  ext_w <- as.double(tr_ext(rw))[c(1L, 3L, 2L, 4L)]
  # The output grid covers the transformed corners to within one output pixel.
  px <- (ext_w[2L] - ext_w[1L]) / dim(rw)[2L]
  py <- (ext_w[4L] - ext_w[3L]) / dim(rw)[1L]
  expect_lte(abs(ext_w[1L] - corners_3857[1L, 1L]), px)
  expect_lte(abs(ext_w[2L] - corners_3857[2L, 1L]), px)
  expect_lte(abs(ext_w[3L] - corners_3857[1L, 2L]), py)
  expect_lte(abs(ext_w[4L] - corners_3857[2L, 2L]), py)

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
    rw_tmpl <- tr_warp(r, tmpl, resampling = "bilinear")
    sr_warped <- terra::project(as_terra(r), as_terra(tmpl), method = "bilinear")
    m_tr <- as.matrix(rw_tmpl, wide = TRUE)[2:15, 2:15]
    m_te <- matrix(terra::values(sr_warped), 16L, 16L, byrow = TRUE)[2:15, 2:15]
    expect_equal(m_tr, m_te, tolerance = 5e-2)
  }
})

test_that("tr_crop masks and all 6 tr_dem products match analytical solutions", {
  # Crop + Polygon mask
  r10 <- tr_rast(matrix(10, 10, 10), ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10), crs = "EPSG:4326")
  poly <- tr_vect("POLYGON ((2 2, 8 2, 8 8, 2 8, 2 2))", crs = "EPSG:4326")
  rc <- tr_crop(r10, poly, mask = TRUE)
  expect_identical(dim(rc), c(6L, 6L, 1L))
  expect_true(all(tr_values(rc) == 10))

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

test_that("tr_zonal computes exact fractional pixel-area coverage reductions", {
  r <- tr_rast(matrix(c(10, 30, 20, 40), nrow = 2, ncol = 2, byrow = TRUE),
               ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:3857")
  zone <- tr_vect("POLYGON ((0 1, 1.5 1, 1.5 2, 0 2, 0 1))", crs = "EPSG:3857")
  zres <- tr_zonal_stats(zone, r, stats = c("mean", "sum", "min", "max", "quantile_50"), fractional = TRUE)
  expect_equal(zres$mean, (1.0 * 10 + 0.5 * 30) / 1.5, tolerance = 1e-6)
  expect_equal(zres$sum, 1.0 * 10 + 0.5 * 30, tolerance = 1e-6)
  expect_equal(zres$min, 10)
  expect_equal(zres$max, 30)
})

test_that("bind = TRUE refuses a statistic named like an attribute", {
  r <- tr_rast(matrix(c(10, 30, 20, 40), nrow = 2, ncol = 2, byrow = TRUE),
               ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:3857")
  zone <- tr_vect("POLYGON ((0 0, 2 0, 2 2, 0 2, 0 0))", crs = "EPSG:3857",
                  attrs = data.frame(id = 1L, mean = -1))
  expect_error(tr_zonal_stats(zone, r, stats = "mean", bind = TRUE), "'mean'")
  zb <- tr_zonal_stats(zone, r, stats = c("sum", "max"), bind = TRUE)
  expect_identical(names(zb), c("id", "mean", "sum", "max"))
  expect_equal(zb$mean, -1)
  expect_equal(zb$sum, 100)
})

test_that("an unknown vector creation option is an error and writes nothing", {
  tf <- tempfile(fileext = ".geojson")
  on.exit(unlink(tf), add = TRUE)
  v <- tr_vect(cbind(x = 1:2, y = 1:2), crs = "EPSG:4326")
  expect_error(tr_write(v, tf, creation_options = c(NOT_AN_OPTION = "YES")), "NOT_AN_OPTION")
  expect_false(file.exists(tf))
})


test_that("tr_dem leaves edge cells as nodata unless compute_edges = TRUE, as gdaldem does", {
  m <- outer(1:6, 1:6, function(i, j) 3 * i + 4 * j)
  dem <- tr_rast(m, ext = c(xmin = 0, ymin = 0, xmax = 60, ymax = 60), crs = "EPSG:3857")
  slp <- as.matrix(tr_dem(dem, "slope"), wide = TRUE)
  expect_true(all(is.na(c(slp[1L, ], slp[6L, ], slp[, 1L], slp[, 6L]))))
  expect_false(anyNA(slp[2:5, 2:5]))
  expect_false(anyNA(as.matrix(tr_dem(dem, "slope", compute_edges = TRUE), wide = TRUE)))
  expect_error(tr_dem(dem, "slope", alg = "Wilson"), "gradient")
  expect_error(tr_dem(dem, "TPI", alg = "Horn"), "alg")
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
  r <- tr_rast(matrix(1, 4, 4), ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:3857")
  expect_error(tr_warp(r, res = c(1, 2)), "must be named")
  expect_error(tr_warp(r, size = c(2L, 3L)), "must be named")
  expect_identical(dim(tr_warp(r, size = c(height = 3L, width = 2L))), c(3L, 2L, 1L))
  expect_identical(dim(tr_warp(r, res = c(y = 2, x = 1))), c(2L, 4L, 1L))
})

test_that("points keep names, mask needs polygons, bad indices error, lat/lon matrices, overwrite is staged", {
  p <- tr_transform_points(c(y = 0, x = 10), src_crs = "EPSG:4326", dst_crs = "EPSG:4326")
  expect_equal(unname(p[1, ]), c(10, 0))

  r <- tr_rast(matrix(seq_len(100), 10, 10), ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10), crs = "EPSG:4326")
  expect_error(tr_crop(r, c(xmin = 2, ymin = 2, xmax = 8, ymax = 8), mask = TRUE), "needs polygons")

  pts <- tr_vect(cbind(x = 1:3, y = 1:3), crs = "EPSG:4326")
  expect_error(pts[c(1, 10)], "out of range")

  ll <- tr_vect(cbind(lat = 10, lon = 20), crs = "EPSG:4326")
  expect_equal(unname(tr_ext(ll)[c("xmin", "ymin")]), c(20, 10))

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
  tr_write(tr_vect(cbind(x = 1:3, y = 1:3), crs = "EPSG:4326"), shp)
  tr_write(tr_vect(cbind(x = 1:5, y = 1:5), crs = "EPSG:4326"), shp, overwrite = TRUE)
  expect_equal(dim(tr_vect(shp))[1L], 5L)
  expect_false(any(grepl("^\\.terrio_", list.files(d, all.files = TRUE))))

  skip_if_not_installed("sf")
  s <- sf::st_as_sf(data.frame(x = 1, y = 2), coords = c("x", "y"))
  expect_match(tr_crs(tr_vect(s, crs = "EPSG:3857"))$wkt, "Pseudo-Mercator")
})

test_that("a SpatVector's WKB round-trips", {
  skip_if_not_installed("terra")
  sv <- terra::vect(c("POLYGON ((0 0, 1 0, 1 1, 0 0))", "POLYGON ((0 1, 1 1, 1 2, 0 1))"), crs = "EPSG:4326")
  v <- as_terrio(sv)
  expect_equal(dim(v)[1L], 2L)
  expect_equal(unname(tr_ext(v)), c(0, 0, 1, 2))
})

test_that("a bbox in another CRS than the raster is an error in tr_crop", {
  skip_if_not_installed("sf")
  r <- tr_rast(matrix(1:100, 10, 10), ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10), crs = "EPSG:3857")
  b4326 <- sf::st_bbox(c(xmin = 1, ymin = 1, xmax = 2, ymax = 2), crs = sf::st_crs(4326))
  expect_error(tr_crop(r, b4326), "CRS differs")
  b3857 <- sf::st_bbox(c(xmin = 1, ymin = 1, xmax = 5, ymax = 5), crs = sf::st_crs(3857))
  expect_equal(dim(tr_crop(r, b3857))[1:2], c(4L, 4L))
})

test_that("crop refuses a raster y in another CRS, factor coordinates read by label, unused read filters refused", {
  r <- tr_rast(matrix(1:100, 10, 10), ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10), crs = "EPSG:3857")
  y4326 <- tr_rast(matrix(1:4, 2, 2), ext = c(xmin = 1, ymin = 1, xmax = 2, ymax = 2), crs = "EPSG:4326")
  expect_error(tr_crop(r, y4326), "CRS differs")
  y3857 <- tr_rast(matrix(1:4, 2, 2), ext = c(xmin = 1, ymin = 1, xmax = 5, ymax = 5), crs = "EPSG:3857")
  expect_equal(dim(tr_crop(r, y3857))[1:2], c(4L, 4L))

  df <- data.frame(x = factor(c("10", "20")), y = factor(c("5", "6")))
  v <- tr_vect(df, crs = "EPSG:4326")
  expect_equal(unname(tr_ext(v)), c(10, 5, 20, 6))

  expect_error(tr_vect("POINT (1 2)", ext = c(xmin = 0, ymin = 0, xmax = 1, ymax = 1)), "apply only")
  expect_error(tr_vect(cbind(x = 1:3, y = 1:3), max_features = 1L), "apply only")
})

test_that("geom_cols must name columns, numeric coordinates stay exact, cog with another driver refused", {
  df <- data.frame(lon = 0.1 + 0.2, lat = 1)
  expect_error(tr_vect(df, geom_cols = c("lng", "lat")), "geom_cols")
  v <- tr_vect(df, crs = "EPSG:4326")
  expect_identical(unname(tr_ext(v))[1L], 0.1 + 0.2)
  r <- tr_rast(matrix(1:4, 2, 2), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:4326")
  expect_error(tr_write(r, tempfile(fileext = ".png"), driver = "PNG", cog = TRUE), "conflicts")
})

test_that("multi-band weights and arguments a file read would drop are refused", {
  r <- tr_rast(matrix(1:100, 10, 10), ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10), crs = "EPSG:4326")
  w2 <- tr_rast(array(1, c(10, 10, 2)), ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10), crs = "EPSG:4326")
  zones <- tr_vect("POLYGON ((1 1, 9 1, 9 9, 1 9, 1 1))", crs = "EPSG:4326")
  expect_error(tr_zonal_stats(zones, r, weights = w2), "single-band")

  f <- tempfile(fileext = ".tif")
  tr_write(r, f)
  expect_error(tr_rast(f, crs = "EPSG:3857"), "apply only")
  expect_error(tr_rast(readBin(f, "raw", file.size(f)), nodata = 0), "apply only")

  g <- tempfile(fileext = ".geojson")
  tr_write(zones, g)
  expect_error(tr_vect(g, crs = "EPSG:3857"), "carry their own")
})

test_that("bad overview factors are refused and a saved raster whose file is gone names it", {
  r <- tr_rast(matrix(1:64, 8, 8), ext = c(xmin = 0, ymin = 0, xmax = 8, ymax = 8), crs = "EPSG:4326")
  expect_error(tr_write(r, tempfile(fileext = ".tif"), overviews = -2L), ">= 2")
  expect_error(tr_write(r, tempfile(fileext = ".tif"), overviews = 1L), ">= 2")

  f <- tempfile(fileext = ".tif")
  tr_write(r, f)
  rds <- tempfile(fileext = ".rds")
  saveRDS(tr_rast(f), rds)
  unlink(f)
  expect_error(dim(readRDS(rds)), "Can't reopen")
})

test_that("band names match the band count, named matrices name coordinates, vector paths found without jsonlite", {
  expect_error(tr_rast(array(1, c(2, 2, 3)), names = "a"), "1 value\\(s\\) for 3 band")
  expect_error(tr_vect(cbind(id = 1:3, value = 4:6)), "coordinate columns")
  expect_equal(unname(tr_ext(tr_vect(cbind(1:3, 4:6))))[c(1, 3)], c(1, 3))

  r <- tr_rast(matrix(1:4, 2, 2), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:4326")
  f <- tempfile(fileext = ".tif")
  tr_write(r, f)
  g <- tempfile(fileext = ".geojson")
  tr_write(tr_vect("POINT (1 2)", crs = "EPSG:4326"), g)
  # tr_info() without jsonlite: the JSON text, unparsed.
  unparsed <- function(x, ...) {
    list(json = if (grepl("geojson$", x)) .vect_handle(tr_vect(x))$info_json() else .with_rast_io(tr_rast(x), function(h) h$info_json(FALSE)))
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

test_that("tr_rast() refuses read arguments for an existing raster and tracks its file", {
  r <- tr_rast(matrix(1:4, 2, 2), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:4326")
  expect_identical(tr_rast(r), r)
  expect_error(tr_rast(r, crs = "EPSG:3857"), "tr_crs<-")
  expect_error(tr_rast(r, names = "a"), "names<-")
  expect_error(tr_rast(r, lazy = FALSE), "apply only")

  tf <- tempfile(fileext = ".tif")
  on.exit(unlink(tf), add = TRUE)
  tr_write(r, tf)
  r_lazy <- tr_rast(tf)
  expect_identical(r_lazy$file_stamp, terrio:::.file_stamp(tf))
  names(r_lazy) <- "renamed"
  expect_identical(r_lazy$file_stamp, terrio:::.file_stamp(tf))
  Sys.sleep(1.1)
  tr_write(tr_rast(matrix(5:8, 2, 2), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:4326"), tf, overwrite = TRUE)
  # The file was replaced: as_terra() must not hand terra the new file for this handle.
  expect_false(identical(r_lazy$file_stamp, terrio:::.file_stamp(tf)))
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
  r <- tr_rast(matrix(1:4, 2, 2), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:4326")
  expect_error(r[c(TRUE, TRUE, TRUE), ], "longer than")
  fc <- '{"type":"FeatureCollection","features":[{"type":"Feature","properties":{},"geometry":{"type":"Point","coordinates":[1,2]}},{"type":"Feature","properties":{},"geometry":{"type":"Point","coordinates":[3,4]}}]}'
  expect_error(tr_vect(c(fc, "POINT (5 6)")), "one geometry")
  if (requireNamespace("sf", quietly = TRUE)) {
    bb <- sf::st_bbox(c(xmin = -100, ymin = 18, xmax = -98, ymax = 20), crs = sf::st_crs(4326))
    expect_error(tr_rast(matrix(1:4, 2, 2), ext = bb, crs = "EPSG:3857"), "bbox's CRS")
  }
})
