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

  lvl <- 50 + 1 / 3
  prec_v <- tr_contour(dem, levels = lvl)
  df_prec <- as.data.frame(prec_v)
  expect_gt(nrow(df_prec), 0L)
  expect_equal(df_prec$ELEV[1L], lvl, tolerance = 1e-15)

  expect_error(tr_contour(dem, band = 0L), "1-based")
  expect_error(tr_contour(dem, band = 1.5), "1-based")
  expect_error(tr_contour(dem, band = Inf), "1-based")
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

  # Missing `size` dimension follows the input layer's aspect ratio (1:1 here),
  # even when `ext` has a different aspect ratio (matching GDAL 3.13.3).
  r_aspect_ext <- tr_rasterize(poly, burn = 1, size = c(width = 8L, height = 0L),
                               ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 20))
  expect_identical(dim(r_aspect_ext), c(8L, 8L, 1L))

  expect_error(tr_rasterize(poly, res = 1), "burn|attribute")
  expect_error(tr_rasterize(poly, burn = 1, res = 1, size = c(width = 5L, height = 5L)), "not both")
  expect_error(tr_rasterize(poly, burn = 1, like = r_burn, background = r_burn), "not both")
  expect_error(tr_rasterize(poly, burn = 1, like = r_burn, res = 2), "already sets")
  expect_error(tr_rasterize(poly, burn = 1, like = r_burn, size = c(width = 5L, height = 5L)), "already sets")
  expect_error(tr_rasterize(poly, burn = 1, like = r_burn, ext = c(xmin = 0, ymin = 0, xmax = 5, ymax = 5)), "already sets")
  expect_error(tr_rasterize(poly, burn = 1, like = r_burn, target_aligned_pixels = TRUE), "already sets")
  expect_error(tr_rasterize(poly, burn = 1, res = c(1, 1)), "named")
  expect_error(tr_rasterize(poly, burn = 1, size = c(width = 10.7, height = 5)), "integer")
  expect_error(tr_rasterize(poly, burn = 1, res = 1, ext = c(0, 0, 10, 10)))
  expect_error(tr_rasterize(poly, burn = NA, res = 1), "NA")
  expect_error(tr_rasterize(poly, burn = NaN, datatype = "Int32", res = 1), "NaN")
  expect_error(tr_rasterize(poly, burn = 1, init = NaN, datatype = "Int32", res = 1), "NaN")
  r_int_bg <- tr_rasterize(poly, burn = 1, datatype = "Int32", res = 1,
                           ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10))
  expect_error(tr_rasterize(poly, burn = NaN, background = r_int_bg), "NaN")
  expect_error(tr_rasterize(poly, attribute = NA_character_, res = 1), "character")

  r_nan <- tr_rasterize(poly, burn = 5, init = NaN, nodata = NaN, res = 1,
                        ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10))
  arr_nan <- tr_read(r_nan)[, , 1L]
  expect_equal(arr_nan[8L, 3L], 5)
  expect_true(is.na(arr_nan[5L, 5L]))

  r_crs <- tr_rasterize(poly, burn = 5, res = 1,
                        ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10), crs = "EPSG:3857")
  expect_identical(tr_crs(r_crs)$epsg, 3857L)
  expect_equal(as.numeric(tr_read(r_crs)[8L, 3L, 1L]), 5)

  tmpl_3857_box <- tr_raster(
    matrix(0, nrow = 10L, ncol = 10L),
    ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10),
    crs = "EPSG:3857"
  )
  r_like_crs <- tr_rasterize(poly, burn = 9, like = tmpl_3857_box, crs = "EPSG:4326")
  expect_identical(tr_crs(r_like_crs)$epsg, 4326L)
  expect_equal(as.numeric(tr_read(r_like_crs)[8L, 3L, 1L]), 9)

  tmpl_path <- tempfile(fileext = ".tif")
  on.exit(unlink(tmpl_path), add = TRUE)
  tr_write(r_burn, tmpl_path)
  r_lazy_like <- tr_rasterize(poly, burn = 4, like = tr_raster(tmpl_path, lazy = TRUE))
  expect_identical(dim(r_lazy_like), dim(r_burn))
  expect_identical(tr_crs(r_lazy_like)$epsg, 4326L)
  expect_equal(as.numeric(tr_read(r_lazy_like)[8L, 3L, 1L]), 4)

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

test_that("tr_rasterize() refuses an sf::st_bbox() in another CRS than the output grid", {
  skip_if_not_installed("sf")
  poly <- tr_vector("POLYGON ((1 1, 4 1, 4 4, 1 4, 1 1))", crs = "EPSG:4326")
  poly_3857 <- tr_to_crs(poly, "EPSG:3857")
  bb_4326 <- sf::st_bbox(c(xmin = 0, ymin = 0, xmax = 10, ymax = 10), crs = sf::st_crs(4326))

  expect_error(tr_rasterize(poly_3857, burn = 1, res = 1000, ext = bb_4326), "CRS differs")

  r_ok <- tr_rasterize(poly, burn = 5, res = 1, ext = bb_4326)
  expect_identical(dim(r_ok), c(10L, 10L, 1L))
  expect_equal(as.numeric(tr_read(r_ok)[8L, 3L, 1L]), 5)

  r_override <- tr_rasterize(poly_3857, burn = 5, res = 1, ext = bb_4326, crs = "EPSG:4326")
  expect_identical(tr_crs(r_override)$epsg, 4326L)
})
