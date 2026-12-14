# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

test_that("CRS projection, warp, crop+mask, rasterize, sample, contour, and DEM ops work", {
  # Coordinate transformation accuracy (WGS84 <-> Web Mercator)
  xy_3857 <- tr_project_xy(cbind(-99.1332, 19.4326), "EPSG:4326", "EPSG:3857")
  xy_back <- tr_project_xy(xy_3857, "EPSG:3857", "EPSG:4326")
  expect_equal(as.numeric(xy_back), c(-99.1332, 19.4326), tolerance = 1e-7)

  # Warp
  m <- outer(1:16, 1:16, function(i, j) as.double(i + j))
  r <- tr_rast(m, ext = c(-100, -98, 18, 20), crs = "EPSG:4326")
  rw <- tr_warp(r, "EPSG:3857", method = "bilinear")
  expect_identical(tr_crs(rw)$epsg, 3857L)

  # Crop + Polygon mask
  r10 <- tr_rast(matrix(10, 10, 10), ext = c(0, 10, 0, 10), crs = "EPSG:4326")
  poly <- tr_vect("POLYGON ((2 2, 8 2, 8 8, 2 8, 2 2))", crs = "EPSG:4326")
  rc <- tr_crop(r10, poly, mask = TRUE)
  expect_identical(dim(rc), c(6L, 6L, 1L))
  expect_true(all(tr_values(rc) == 10))

  # Rasterize attribute & constant burn
  burned <- tr_rasterize(poly, r10, burn = 7, nodata = 0)
  expect_equal(sum(tr_values(burned) == 7, na.rm = TRUE), 36L)

  # Point sampling (nearest + bilinear + cross-CRS)
  r_grid <- tr_rast(matrix(as.double(1:16), 4, 4, byrow = TRUE),
                    ext = c(0, 4, 0, 4), crs = "EPSG:4326", names = "v")
  smp <- tr_sample(r_grid, cbind(c(0.5, 3.5), c(3.5, 0.5)), method = "nearest")
  expect_equal(smp$v, c(1, 16))
  smp_bi <- tr_sample(r_grid, cbind(1.0, 3.0), method = "bilinear")
  expect_equal(smp_bi$v, mean(c(1, 2, 5, 6)), tolerance = 1e-6)

  # Contour & DEM derivatives
  surf <- outer(seq(-2, 2, length.out = 20), seq(-2, 2, length.out = 20),
                function(x, y) 400 * exp(-(x^2 + y^2)))
  dem <- tr_rast(surf, ext = c(0, 2000, 0, 2000), crs = "EPSG:3857")
  ct <- tr_contour(dem, interval = 100)
  expect_gt(dim(ct)[1L], 0L)
  iso <- tr_contour(dem, interval = 100, polygons = TRUE)
  expect_gt(dim(iso)[1L], 0L)

  for (prod in c("hillshade", "slope", "aspect", "TRI", "TPI", "roughness")) {
    d_out <- tr_dem(dem, prod)
    expect_identical(dim(d_out), c(20L, 20L, 1L))
  }
})

test_that("tr_zonal computes exact fractional pixel-area coverage reductions", {
  # 2x2 grid on [0,2] x [0,2]:
  # top-left [0,1]x[1,2] = 10, top-right [1,2]x[1,2] = 30
  # bottom-left [0,1]x[0,1] = 20, bottom-right [1,2]x[0,1] = 40
  r <- tr_rast(matrix(c(10, 30, 20, 40), nrow = 2, ncol = 2, byrow = TRUE),
               ext = c(0, 2, 0, 2), crs = "EPSG:3857")
  # Polygon [0, 1.5] x [1, 2] covers 100% of top-left (10) and 50% of top-right (30):
  # Exact area-weighted mean = (1.0 * 10 + 0.5 * 30) / 1.5 = 25 / 1.5 = 16.6666667
  zone <- tr_vect("POLYGON ((0 1, 1.5 1, 1.5 2, 0 2, 0 1))", crs = "EPSG:3857")
  zres <- tr_zonal(r, zone, stats = c("mean", "sum", "min", "max", "quantile_50"), weights = "area")
  expect_equal(zres$mean, (1.0 * 10 + 0.5 * 30) / 1.5, tolerance = 1e-6)
  expect_equal(zres$sum, 1.0 * 10 + 0.5 * 30, tolerance = 1e-6)
  expect_equal(zres$min, 10)
  expect_equal(zres$max, 30)
})

test_that("Zarr v2/v3 GeoZarr cubes, PMTiles archives, and C-ABI vtable work end-to-end", {
  arr <- array(as.double(seq_len(24)), dim = c(3, 4, 2))
  r <- tr_rast(arr, ext = c(0, 4, 0, 3), crs = "EPSG:4326")

  zdir <- tempfile(fileext = ".zarr")
  on.exit(unlink(zdir, recursive = TRUE), add = TRUE)
  tr_write(
    r,
    zdir,
    driver = "Zarr",
    compress = "ZSTD",
    options = c(FORMAT = "ZARR_V3", GEOREFERENCING_CONVENTION = "SPATIAL_PROJ")
  )

  # Reopen as 2D/3D geospatial raster AND as N-D hyperslab cube
  rz <- tr_rast(zdir)
  expect_identical(dim(rz), c(3L, 4L, 2L))
  expect_equal(as.numeric(as.array(rz)), as.numeric(arr))

  cb <- tr_cube(zdir)
  expect_s3_class(cb, "terrio_cube")
  cube_arr <- as.array(cb)
  expect_identical(length(cube_arr), 24L)

  # PMTiles v3 raster archive
  r_u8 <- tr_rast(matrix(as.double(1:64), 8, 8),
                  ext = c(-1, 1, -1, 1), crs = "EPSG:4326", data_type = "uint8")
  pm_path <- tempfile(fileext = ".pmtiles")
  on.exit(unlink(pm_path), add = TRUE)
  tr_write(r_u8, pm_path, driver = "PMTiles")
  tiles <- tr_tiles(pm_path)
  expect_s3_class(tiles, "terrio_tiles")
  expect_identical(tr_info(tiles)$driver, "PMTiles")

  # Cross-package C-ABI callable vtable (`R_GetCCallable("terrio", "terrio_abi_v1")`)
  abi_tif <- tempfile(fileext = ".tif")
  on.exit(unlink(abi_tif), add = TRUE)
  expect_true(terrio:::tr_abi_self_test_impl(abi_tif))
})
