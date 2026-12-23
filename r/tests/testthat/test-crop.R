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
  expect_equal(as.numeric(tr_bounds(out)), c(500000, 4427700, 534200, 4466700), tolerance = 1e-9)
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
  expect_equal(as.numeric(tr_bounds(out)), c(500000, 4450000, 510000, 4460000), tolerance = 1e-9)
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
  expect_equal(as.numeric(tr_bounds(out)), c(4750000, 550000, 6350000, 3200000), tolerance = 1e-9)
})

test_that("tr_clip(snap = ) supports 'out', 'in', and 'near' on extents and raster templates", {
  r <- tr_raster(matrix(seq_len(100), 10L, 10L, byrow = TRUE),
                 ext = c(xmin = 100, ymin = 100, xmax = 200, ymax = 200), crs = "EPSG:3857")
  ext <- c(xmin = 112, ymin = 148, xmax = 138, ymax = 173)

  c_out <- tr_clip(r, ext, snap = "out")
  expect_identical(dim(c_out)[1:2], c(4L, 3L))
  expect_equal(as.numeric(tr_bounds(c_out)), c(110, 140, 140, 180))
  expect_equal(as.matrix(c_out), as.matrix(r)[3:6, 2:4], ignore_attr = TRUE)

  c_near <- tr_clip(r, ext, snap = "near")
  expect_identical(dim(c_near)[1:2], c(2L, 3L))
  expect_equal(as.numeric(tr_bounds(c_near)), c(110, 150, 140, 170))
  expect_equal(as.matrix(c_near), as.matrix(r)[4:5, 2:4], ignore_attr = TRUE)

  c_in <- tr_clip(r, ext, snap = "in")
  expect_identical(dim(c_in)[1:2], c(2L, 1L))
  expect_equal(as.numeric(tr_bounds(c_in)), c(120, 150, 130, 170))
  expect_equal(as.matrix(c_in), as.matrix(r)[4:5, 3L, drop = FALSE], ignore_attr = TRUE)

  # Half-pixel tie-breaking in "near" and 0.001-pixel tolerance in "in"
  expect_equal(as.numeric(tr_bounds(tr_clip(r, c(xmin = 115, ymin = 145, xmax = 135, ymax = 175), snap = "near"))),
               c(110, 140, 140, 180))
  expect_equal(as.numeric(tr_bounds(tr_clip(r, c(xmin = 115.01, ymin = 145.01, xmax = 134.99, ymax = 174.99), snap = "near"))),
               c(120, 150, 130, 170))
  expect_equal(as.numeric(tr_bounds(tr_clip(r, c(xmin = 110.005, ymin = 149.995, xmax = 129.995, ymax = 180.005), snap = "in"))),
               c(110, 150, 130, 180))

  # Fractional-resolution half-pixel tie under IEEE-754 round-trip error
  r_frac <- tr_raster(matrix(seq_len(100), 10L, 10L, byrow = TRUE),
                      ext = c(xmin = 100, ymin = 100, xmax = 101, ymax = 200), crs = "EPSG:3857")
  expect_equal(as.numeric(tr_bounds(tr_clip(r_frac, c(xmin = 100.15, ymin = 145, xmax = 100.35, ymax = 175), snap = "near"))),
               c(100.1, 140, 100.4, 180), tolerance = 1e-9)

  # Raster template input
  tmpl <- tr_raster(matrix(1, 2L, 2L), ext = ext, crs = "EPSG:3857")
  expect_equal(as.numeric(tr_bounds(tr_clip(r, tmpl, snap = "in"))), c(120, 150, 130, 170))
})

test_that("tr_clip(snap = ) supports 'out', 'in', and 'near' on same-CRS and cross-CRS vector bounds", {
  r <- tr_raster(matrix(seq_len(100), 10L, 10L, byrow = TRUE),
                 ext = c(xmin = 100, ymin = 100, xmax = 200, ymax = 200), crs = "EPSG:32613")
  poly <- tr_vector("POLYGON ((112 148, 138 148, 138 173, 112 173, 112 148))", crs = "EPSG:32613")

  expect_equal(as.numeric(tr_bounds(tr_clip(r, poly, snap = "out"))), c(110, 140, 140, 180))
  expect_equal(as.numeric(tr_bounds(tr_clip(r, poly, snap = "near"))), c(110, 150, 140, 170))
  expect_equal(as.numeric(tr_bounds(tr_clip(r, poly, snap = "in"))), c(120, 150, 130, 170))

  r_utm <- utm_raster()
  poly_wgs <- tr_vector("POLYGON ((-105 40, -104.7 40.1, -104.6 40.3, -104.9 40.35, -105 40))", crs = "EPSG:4326")
  b_out <- as.numeric(tr_bounds(tr_clip(r_utm, poly_wgs, snap = "out")))
  b_near <- as.numeric(tr_bounds(tr_clip(r_utm, poly_wgs, snap = "near")))
  b_in <- as.numeric(tr_bounds(tr_clip(r_utm, poly_wgs, snap = "in")))
  expect_equal(b_out, c(500000, 4427700, 534200, 4466700), tolerance = 1e-9)
  expect_equal(b_near, c(500000, 4427800, 534100, 4466700), tolerance = 1e-9)
  expect_equal(b_in, c(500000, 4427800, 534100, 4466600), tolerance = 1e-9)
})

test_that("tr_clip(snap = ) rejects empty snapped windows, out-of-bounds extents, invalid snap values, and mask = TRUE", {
  r <- tr_raster(matrix(seq_len(100), 10L, 10L, byrow = TRUE),
                 ext = c(xmin = 100, ymin = 100, xmax = 200, ymax = 200), crs = "EPSG:3857")
  poly <- tr_vector("POLYGON ((112 148, 138 148, 138 173, 112 173, 112 148))", crs = "EPSG:3857")

  expect_error(tr_clip(r, c(xmin = 112, ymin = 152, xmax = 118, ymax = 158), snap = "in"), "no whole pixel")
  expect_error(tr_clip(r, c(xmin = 115.1, ymin = 155.1, xmax = 124.9, ymax = 164.9), snap = "near"), "no whole pixel")
  expect_error(tr_clip(r, c(xmin = 96, ymin = 150, xmax = 130, ymax = 180), snap = "near"), "within the source")
  expect_error(tr_clip(r, c(xmin = 112, ymin = 148, xmax = 138, ymax = 173), snap = "invalid"), "snap")
  expect_error(tr_clip(r, poly, mask = TRUE, snap = "in"), "mask = FALSE")
})

test_that("tr_clip(snap = ) agrees with terra::crop(snap = ) across 'out', 'in', and 'near'", {
  skip_if_not_installed("terra")
  r <- tr_raster(matrix(seq_len(100), 10L, 10L, byrow = TRUE),
                 ext = c(xmin = 100, ymin = 100, xmax = 200, ymax = 200), crs = "EPSG:3857")
  sr <- as_terra(r)
  ext <- c(xmin = 112, ymin = 148, xmax = 138, ymax = 173)
  te <- terra::ext(112, 138, 148, 173)

  for (mode in c("out", "in", "near")) {
    tr_out <- tr_clip(r, ext, snap = mode)
    te_out <- terra::crop(sr, te, snap = mode)
    expect_equal(as.numeric(tr_bounds(tr_out)), as.numeric(as.vector(terra::ext(te_out)))[c(1L, 3L, 2L, 4L)], tolerance = 1e-9)
    expect_equal(as.matrix(tr_out), matrix(terra::values(te_out), nrow = terra::nrow(te_out), ncol = terra::ncol(te_out), byrow = TRUE), ignore_attr = TRUE)
  }
})
