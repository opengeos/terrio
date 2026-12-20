# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

test_that("tr_contour() extracts line and polygon contours with intervals, fixed levels, and Z", {
  m <- outer(seq(-2, 2, length.out = 16), seq(-2, 2, length.out = 16),
             function(x, y) 100 * exp(-(x^2 + y^2)))
  dem <- tr_raster(m, ext = c(xmin = 0, ymin = 0, xmax = 160, ymax = 160), crs = "EPSG:3857")

  lines_v <- tr_contour(dem, interval = 25, layer_name = "iso")
  expect_s3_class(lines_v, "terrio_vect")
  expect_identical(tr_list_layers(lines_v), "iso")
  expect_identical(tr_crs(lines_v)$epsg, 3857L)
  df_lines <- as.data.frame(lines_v)
  expect_true("ELEV" %in% names(df_lines))
  expect_gt(nrow(df_lines), 0L)
  expect_true(all(df_lines$ELEV %% 25 == 0))

  poly_v <- tr_contour(dem, levels = c("min", 50, "max"), polygons = TRUE)
  df_poly <- as.data.frame(poly_v)
  expect_true(all(c("ELEV_MIN", "ELEV_MAX") %in% names(df_poly)))
  expect_gt(nrow(df_poly), 0L)

  z_v <- tr_contour(dem, levels = 50, with_z = TRUE)
  wkt_z <- as.data.frame(z_v, geometry = "wkt")$geometry
  expect_true(any(grepl("Z", wkt_z)))

  expect_error(tr_contour(dem, band = 0L), "1-based")
  expect_error(tr_contour(dem, levels = "bad"), "invalid contour level")
  expect_error(tr_contour(dem, levels = c(25, NA)), "NA")
  expect_error(tr_contour(dem, levels = "NaN"), "invalid contour level")
})

test_that("tr_rasterize() burns constants, attributes, SQL filters, templates, and backgrounds", {
  poly <- tr_vector(
    c("POLYGON ((1 1, 4 1, 4 4, 1 4, 1 1))", "POLYGON ((6 6, 9 6, 9 9, 6 9, 6 6))"),
    attrs = data.frame(val = c(10, 20), keep = c(1L, 0L)),
    crs = "EPSG:4326"
  )

  r_burn <- tr_rasterize(poly, burn = 5, res = 1, ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10))
  expect_s3_class(r_burn, "terrio_rast")
  expect_identical(dim(r_burn), c(10L, 10L, 1L))
  expect_identical(tr_crs(r_burn)$epsg, 4326L)
  arr <- tr_read(r_burn)[, , 1L]
  expect_equal(arr[8L, 3L], 5)
  expect_true(is.na(arr[5L, 5L]))

  r_attr <- tr_rasterize(poly, attribute = "val", where = "keep = 1", like = r_burn, nodata = -9999, init = 0)
  arr_attr <- tr_read(r_attr)[, , 1L]
  expect_equal(arr_attr[8L, 3L], 10)
  expect_equal(arr_attr[3L, 8L], 0)

  r_bg <- tr_rasterize(poly, burn = 3, background = r_burn, add = TRUE)
  expect_equal(as.numeric(tr_read(r_bg)[8L, 3L, 1L]), 8)

  r_aspect <- tr_rasterize(poly, burn = 1, size = c(width = 8L, height = 0L),
                           ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10))
  expect_identical(dim(r_aspect), c(8L, 8L, 1L))

  expect_error(tr_rasterize(poly, res = 1), "burn|attribute")
  expect_error(tr_rasterize(poly, burn = 1, res = 1, size = c(width = 5L, height = 5L)), "not both")
  expect_error(tr_rasterize(poly, burn = 1, res = c(1, 1)), "named")
  expect_error(tr_rasterize(poly, burn = 1, res = 1, ext = c(0, 0, 10, 10)))
  expect_error(tr_rasterize(poly, burn = NA, res = 1), "NA")
  expect_error(tr_rasterize(poly, attribute = NA_character_, res = 1), "character")

  b_3857 <- tr_bounds(tr_to_crs(poly, "EPSG:3857"))
  tmpl_3857 <- tr_raster(
    matrix(0, nrow = 10L, ncol = 10L),
    ext = c(xmin = b_3857[["xmin"]], ymin = b_3857[["ymin"]],
            xmax = b_3857[["xmax"]], ymax = b_3857[["ymax"]]),
    crs = "EPSG:3857"
  )
  r_reproj <- tr_rasterize(poly, burn = 7, like = tmpl_3857)
  expect_identical(tr_crs(r_reproj)$epsg, 3857L)
  expect_equal(max(tr_read(r_reproj), na.rm = TRUE), 7)
})
