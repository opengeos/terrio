# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

utm_raster <- function() {
  tr_raster(
    matrix(seq_len(600 * 1200), 600, 1200, byrow = TRUE),
    ext = c(xmin = 440000, ymin = 4420000, xmax = 560000, ymax = 4480000),
    crs = "EPSG:32613",
    nodata = -9999
  )
}

test_that("tr_clip() of a raster to a vector in another CRS covers the transformed bounds", {
  r <- utm_raster()
  poly <- tr_vector("POLYGON ((-105 40, -104.7 40.1, -104.6 40.3, -104.9 40.35, -105 40))", crs = "EPSG:4326")
  out <- tr_clip(r, poly)
  # GDAL 3.13.3: gdal raster clip --like poly.geojson --only-bbox
  # (1200x600 EPSG:32613 raster at 100 m): 342x390, origin (500000, 4466700).
  expect_identical(dim(out)[1:2], c(390L, 342L))
  expect_equal(unname(tr_bounds(out)), c(500000, 4427700, 534200, 4466700), tolerance = 1e-9)
  # Values and nodata are those of the source window: rows 134-523, columns 601-942.
  expect_equal(as.matrix(out), as.matrix(r)[134:523, 601:942], ignore_attr = TRUE)
  expect_identical(tr_info(out)$bands$nodata, -9999)
})

test_that("tr_clip() of a raster to a vector in the same CRS snaps to whole pixels", {
  r <- utm_raster()
  poly <- tr_vector("POLYGON ((500050 4450050, 510000 4450050, 510000 4460000, 500050 4460000, 500050 4450050))",
                    crs = "EPSG:32613")
  out <- tr_clip(r, poly)
  expect_identical(dim(out)[1:2], c(100L, 100L))
  expect_equal(unname(tr_bounds(out)), c(500000, 4450000, 510000, 4460000), tolerance = 1e-9)
})

test_that("tr_clip() to a vector partly beyond the raster CRS's domain covers the part that transforms", {
  # Orthographic raster seen from (0, 0); the polygon's east half (lon > 90) is beyond the horizon.
  r <- tr_raster(
    matrix(seq_len(130 * 130), 130, 130, byrow = TRUE),
    ext = c(xmin = 0, ymin = 0, xmax = 6500000, ymax = 6500000),
    crs = "+proj=ortho +lat_0=0 +lon_0=0 +R=6371000 +units=m +no_defs"
  )
  poly <- tr_vector("POLYGON ((60 5, 120 5, 120 30, 60 30, 60 5))", crs = "EPSG:4326")
  out <- tr_clip(r, poly)
  # GDAL 3.13.3 gdal raster clip --like --only-bbox: 32x53, origin (4750000, 3200000); its
  # TransformBounds ignores the samples that do not transform.
  expect_identical(dim(out)[1:2], c(53L, 32L))
  expect_equal(unname(tr_bounds(out)), c(4750000, 550000, 6350000, 3200000), tolerance = 1e-9)
})
