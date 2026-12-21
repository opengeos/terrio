# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

utm_raster <- function() {
  tr_raster(
    matrix(seq_len(600 * 1200), 600, 1200, byrow = TRUE),
    ext = c(xmin = 440000, ymin = 4420000, xmax = 560000, ymax = 4480000),
    crs = "EPSG:32613"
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
})

test_that("tr_clip() of a raster to a vector in the same CRS snaps to whole pixels", {
  r <- utm_raster()
  poly <- tr_vector("POLYGON ((500050 4450050, 510000 4450050, 510000 4460000, 500050 4460000, 500050 4450050))",
                    crs = "EPSG:32613")
  out <- tr_clip(r, poly)
  expect_identical(dim(out)[1:2], c(100L, 100L))
  expect_equal(unname(tr_bounds(out)), c(500000, 4450000, 510000, 4460000), tolerance = 1e-9)
})
