# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

test_that("tr_sample reproduces an analytical linear plane across all resampling methods", {
  # z(c, r) = 10 + 4*(c + 0.5) + 6*(r + 0.5) on a 10x10 grid
  cols <- seq(0.5, 9.5, by = 1)
  rows <- seq(0.5, 9.5, by = 1)
  m <- outer(rows, cols, function(r, c) 10 + 4 * c + 6 * r)
  r <- tr_raster(m, ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10), crs = "EPSG:3857", names = "elev")

  pts <- cbind(x = c(2.5, 4.25, 6.75), y = c(3.5, 5.75, 2.25))
  expected_linear <- 10 + 4 * pts[, "x"] + 6 * pts[, "y"]

  out_near <- tr_sample(r, pts, resampling = "nearest")
  expect_identical(names(out_near), "elev")
  expect_equal(out_near$elev[1L], expected_linear[1L], tolerance = 1e-12)
  expect_equal(out_near$elev[2L], 10 + 4 * (floor(4.25) + 0.5) + 6 * (floor(5.75) + 0.5), tolerance = 1e-12)

  for (method in c("bilinear", "cubic", "cubicspline")) {
    out <- tr_sample(r, pts, resampling = method)
    expect_equal(out$elev, expected_linear, tolerance = 1e-10)
  }

  # Exact 2x2 bilinear center interpolation: matrix(1:4, 2, 2, byrow = TRUE) at (1.0, 1.0) -> 2.5
  r2 <- tr_raster(matrix(1:4, 2L, 2L, byrow = TRUE), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:3857")
  expect_equal(tr_sample(r2, c(1.0, 1.0), resampling = "bilinear")[[1L]], 2.5, tolerance = 1e-12)
})

test_that("tr_sample handles pixel, dataset, and cross-CRS position_crs defaults and transforms", {
  m <- matrix(seq_len(20), nrow = 4L, ncol = 5L, byrow = TRUE)
  # Map extent [100, 150] x [200, 240], 10x10 m pixels, EPSG:32611
  r <- tr_raster(m, ext = c(xmin = 100, ymin = 200, xmax = 150, ymax = 240), crs = "EPSG:32611", names = "band1")

  # Coordinate input defaults to "pixel": center (1.5, 2.5) -> row 3 (1-based), col 2 -> value 12
  expect_equal(tr_sample(r, c(1.5, 2.5))$band1, 12)

  # Dataset coordinates: (115, 215) -> col 1.5, line 2.5 -> value 12
  expect_equal(tr_sample(r, c(115, 215), position_crs = "dataset")$band1, 12)

  # Georeferenced vector defaults to vector CRS; cross-CRS EPSG:4326 matches tr_transform_points()
  ll <- tr_transform_points(c(x = 115, y = 215), src_crs = "EPSG:32611", dst_crs = "EPSG:4326")
  expect_equal(tr_sample(r, ll, position_crs = "EPSG:4326")$band1, 12)
  v_ll <- tr_vector(as.data.frame(ll), crs = "EPSG:4326")
  expect_equal(tr_sample(r, v_ll)$band1, 12)

  # Vector without CRS defaults to "pixel"
  v_nocrs <- tr_vector(cbind(x = 1.5, y = 2.5))
  expect_equal(tr_sample(r, v_nocrs)$band1, 12)
})

test_that("tr_sample enforces named coordinate conventions and validates arguments", {
  r <- tr_raster(matrix(seq_len(16), 4L, 4L, byrow = TRUE), ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:3857")

  # Unnamed 2-col matrix (with and without bind = TRUE)
  expect_equal(tr_sample(r, cbind(c(0.5, 1.5), c(0.5, 0.5)))[[1L]], c(1, 2))
  out_unnamed <- tr_sample(r, cbind(c(0.5, 1.5), c(0.5, 0.5)), bind = TRUE)
  expect_identical(names(out_unnamed), c("x", "y", "lyr.1"))
  expect_equal(out_unnamed$x, c(0.5, 1.5))
  expect_equal(out_unnamed$y, c(0.5, 0.5))
  expect_equal(out_unnamed$lyr.1, c(1, 2))

  # Unnamed length-2 vector with bind = TRUE
  out_vec_unnamed <- tr_sample(r, c(2.5, 1.5), bind = TRUE)
  expect_identical(names(out_vec_unnamed), c("x", "y", "lyr.1"))
  expect_equal(out_vec_unnamed$x, 2.5)
  expect_equal(out_vec_unnamed$y, 1.5)
  expect_equal(out_vec_unnamed$lyr.1, 7)

  # Named matrix in reverse (y, x) order with rownames and extra column
  m_yx <- cbind(y = c(0.5, 1.5), x = c(0.5, 0.5), id = c(10, 20))
  rownames(m_yx) <- c("p1", "p2")
  out_m <- tr_sample(r, m_yx, bind = TRUE)
  expect_identical(names(out_m), c("y", "x", "id", "lyr.1"))
  expect_null(names(out_m$y))
  expect_equal(out_m$lyr.1, c(1, 5))

  # data.frame with factor coordinates
  df_fac <- data.frame(x = factor(c("0.5", "2.5")), y = factor(c("0.5", "1.5")))
  expect_equal(tr_sample(r, df_fac)[[1L]], c(1, 7))

  # Named length-2 numeric vector
  out_v <- tr_sample(r, c(y = 1.5, x = 2.5), bind = TRUE)
  expect_identical(names(out_v), c("y", "x", "lyr.1"))
  expect_equal(out_v$lyr.1, 7)

  # 0-row data.frame
  empty_df <- data.frame(x = numeric(), y = numeric())
  out_empty <- tr_sample(r, empty_df, bind = TRUE)
  expect_identical(nrow(out_empty), 0L)
  expect_identical(names(out_empty), c("x", "y", "lyr.1"))

  # Optional bit64::integer64 length-2 coordinate vector (with and without bind = TRUE)
  if (requireNamespace("bit64", quietly = TRUE)) {
    i64_pt <- bit64::as.integer64(c(1, 2))
    expect_equal(tr_sample(r, i64_pt)[[1L]], 10)
    out_i64 <- tr_sample(r, i64_pt, bind = TRUE)
    expect_identical(names(out_i64), c("x", "y", "lyr.1"))
    expect_equal(out_i64$lyr.1, 10)
  }

  # Input validation errors
  expect_error(tr_sample(r, data.frame(lat = 1, lon = 1)), "named `x` and `y`")
  expect_error(tr_sample(r, matrix(1:6, nrow = 2L, ncol = 3L)), "unnamed 2-column matrix")
  expect_error(tr_sample(r, c(lat = 1, lon = 1)), "named `x` and `y`")
  expect_error(tr_sample(r, data.frame(x = 1, x = 2, y = 3, check.names = FALSE)), "unique `x` and `y`")
  expect_error(tr_sample(r, cbind(c(0.5, Inf), c(0.5, 0.5))), "non-finite")
  expect_error(tr_sample(r, c(0.5, 0.5), bands = 1.5), "1-based integers")
  expect_error(tr_sample(r, c(0.5, 0.5), overview = -1L), ">= 0")
  expect_error(tr_sample(r, c(0.5, 0.5), overview = 0.5), ">= 0")
  expect_error(tr_sample(r, c(0.5, 0.5), position_crs = ""), "position_crs")
  expect_error(tr_sample(r, c(0.5, 0.5), resampling = "average"), "nearest, bilinear, cubic and cubicspline")
})

test_that("tr_sample maps nodata, off-raster, and NA/NaN coordinates to NA", {
  m <- matrix(c(1, -9999, 3, 4), nrow = 2L, ncol = 2L, byrow = TRUE)
  r <- tr_raster(m, ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:3857", nodata = -9999)

  pts <- cbind(x = c(0.5, 1.5, 5.0, NA_real_, NaN), y = c(0.5, 0.5, 5.0, 0.5, 0.5))
  out_pix <- tr_sample(r, pts)
  expect_equal(out_pix$lyr.1, c(1, NA_real_, NA_real_, NA_real_, NA_real_))

  out_ds <- tr_sample(r, cbind(x = c(0.5, 100.0, NA_real_), y = c(1.5, 100.0, 1.5)), position_crs = "dataset")
  expect_equal(out_ds$lyr.1, c(1, NA_real_, NA_real_))

  out_crs <- tr_sample(r, cbind(x = c(0.0, NA_real_), y = c(0.0, 0.0)), position_crs = "EPSG:4326")
  expect_equal(out_crs$lyr.1[1L], 3)
  expect_true(is.na(out_crs$lyr.1[2L]))
})

test_that("tr_sample supports multi-band selection, overview queries, and unscale via PAM metadata", {
  b1 <- matrix(seq_len(64), 8L, 8L, byrow = TRUE)
  b2 <- b1 * 10
  arr <- array(c(b1, b2), dim = c(8L, 8L, 2L))
  r <- tr_raster(arr, ext = c(xmin = 0, ymin = 0, xmax = 8, ymax = 8), crs = "EPSG:3857", names = c("red", "nir"))

  # Select by reversed index, logical, and band name
  s_rev <- tr_sample(r, c(1.5, 2.5), bands = c(2L, 1L))
  expect_identical(names(s_rev), c("nir", "red"))
  expect_equal(as.numeric(s_rev[1L, ]), c(180, 18))

  s_log <- tr_sample(r, c(1.5, 2.5), bands = c(FALSE, TRUE))
  expect_identical(names(s_log), "nir")
  expect_equal(s_log$nir, 180)

  s_nm <- tr_sample(r, c(1.5, 2.5), bands = "red")
  expect_identical(names(s_nm), "red")
  expect_equal(s_nm$red, 18)

  # Overview query on GTiff with overviews
  tif_ov <- tempfile(fileext = ".tif")
  on.exit(unlink(tif_ov), add = TRUE)
  r_ov_src <- tr_raster(
    array(c(matrix(seq_len(16 * 16), 16L, 16L, byrow = TRUE), matrix(seq_len(16 * 16) * 10, 16L, 16L, byrow = TRUE)), dim = c(16L, 16L, 2L)),
    ext = c(xmin = 0, ymin = 0, xmax = 16, ymax = 16),
    crs = "EPSG:3857",
    names = c("red", "nir")
  )
  tr_write(r_ov_src, tif_ov, overviews = 2L)
  r_ov <- tr_raster(tif_ov)
  ov <- tr_overviews(r_ov)
  expect_gte(nrow(ov), 1L)
  s_ov <- tr_sample(r_ov, c(1.5, 2.5), overview = ov$level[1L])
  expect_true(all(is.finite(as.numeric(s_ov[1L, ]))))

  # Unscale = TRUE vs FALSE with PAM .aux.xml (<Scale>2</Scale><Offset>10</Offset>)
  raw_tif <- tempfile(fileext = ".tif")
  aux_xml <- paste0(raw_tif, ".aux.xml")
  on.exit(unlink(c(raw_tif, aux_xml)), add = TRUE)
  tr_write(tr_raster(matrix(1:4, 2L, 2L, byrow = TRUE), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:3857"), raw_tif)
  writeLines(
    '<PAMDataset><PAMRasterBand band="1"><Offset>10</Offset><Scale>2</Scale></PAMRasterBand></PAMDataset>',
    aux_xml
  )
  r_scaled <- tr_raster(raw_tif)
  expect_equal(tr_sample(r_scaled, c(1.5, 0.5), unscale = FALSE)[[1L]], 2)
  expect_equal(tr_sample(r_scaled, c(1.5, 0.5), unscale = TRUE)[[1L]], 14)

  # Unscale on the vector path and explicit position_crs = "pixel" overriding vector CRS
  v_scaled <- tr_vector(data.frame(x = 1.5, y = 1.5), crs = "EPSG:3857")
  expect_equal(tr_sample(r_scaled, v_scaled, unscale = FALSE)[[1L]], 2)
  expect_equal(tr_sample(r_scaled, v_scaled, unscale = TRUE)[[1L]], 14)
  v_pix_override <- tr_vector(data.frame(x = 1.5, y = 0.5), crs = "EPSG:3857")
  expect_equal(tr_sample(r_scaled, v_pix_override, position_crs = "pixel", unscale = TRUE)[[1L]], 14)
})

test_that("tr_sample supports vector layers, polygons, empty geometries, bind attributes, and bridges", {
  r <- tr_raster(matrix(seq_len(16), 4L, 4L, byrow = TRUE), ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:3857", names = "val")

  # Polygon centroids + Date/logical/numeric/character attributes + empty geometry omission alignment
  wkt <- c("POINT (0.5 3.5)", NA_character_, "POLYGON ((1 1, 3 1, 3 3, 1 3, 1 1))")
  attrs <- data.frame(
    label = c("pt", "missing", "poly"),
    flag = c(TRUE, FALSE, TRUE),
    obs_date = as.Date(c("2026-01-01", "2026-01-02", "2026-01-03")),
    stringsAsFactors = FALSE
  )
  v <- tr_vector(wkt, crs = "EPSG:3857", attrs = attrs)

  res_b <- tr_sample(r, v, bind = TRUE)
  expect_identical(nrow(res_b), 2L)
  expect_identical(res_b$label, c("pt", "poly"))
  expect_identical(res_b$flag, c(TRUE, TRUE))
  expect_s3_class(res_b$obs_date, "Date")
  expect_equal(res_b$val[1L], 1)

  # bind = TRUE column collision errors for both vector and coordinate inputs
  v_clash <- tr_vector(data.frame(x = 0.5, y = 3.5, val = 99L), crs = "EPSG:3857")
  expect_error(tr_sample(r, v_clash, bind = TRUE), "'val'")
  expect_error(tr_sample(r, data.frame(x = 0.5, y = 0.5, val = 99L), bind = TRUE), "'val'")

  # bit64::integer64 round-trip and options(terrio.use_bit64 = FALSE) fallback in bind = TRUE
  if (requireNamespace("bit64", quietly = TRUE)) {
    big_ids <- bit64::as.integer64(c("9007199254740993", "-9007199254740995"))
    v64 <- tr_vector(data.frame(x = c(0.5, 1.5), y = c(3.5, 3.5), big_id = big_ids), crs = "EPSG:3857")
    s64 <- tr_sample(r, v64, bind = TRUE)
    expect_s3_class(s64$big_id, "integer64")
    expect_identical(as.character(s64$big_id), c("9007199254740993", "-9007199254740995"))

    old_opt <- options(terrio.use_bit64 = FALSE)
    on.exit(options(old_opt), add = TRUE)
    s_chr <- tr_sample(r, v64, bind = TRUE)
    expect_type(s_chr$big_id, "character")
    expect_identical(s_chr$big_id, c("9007199254740993", "-9007199254740995"))
    options(old_opt)
  }

  # Optional sf bridge (sf inherits from data.frame; must dispatch via vector path)
  if (requireNamespace("sf", quietly = TRUE)) {
    sf_pts <- sf::st_as_sf(data.frame(id = c("a", "b"), px = c(0.5, 2.5), py = c(3.5, 1.5)), coords = c("px", "py"), crs = 3857)
    s_sf <- tr_sample(r, sf_pts, bind = TRUE)
    expect_identical(s_sf$id, c("a", "b"))
    expect_equal(s_sf$val, c(1, 11))
  }

  # Optional terra bridge (SpatVector + terra::extract agreement)
  if (requireNamespace("terra", quietly = TRUE)) {
    sv <- terra::vect(cbind(c(0.5, 2.5), c(3.5, 1.5)), crs = "EPSG:3857")
    s_sv <- tr_sample(r, sv)
    te <- terra::extract(as_terra(r), sv, ID = FALSE)[[1L]]
    expect_equal(s_sv$val, te)
  }

  # Optional wk bridge
  if (requireNamespace("wk", quietly = TRUE)) {
    wpts <- wk::xy(c(0.5, 2.5), c(3.5, 1.5), crs = "EPSG:3857")
    expect_equal(tr_sample(r, wpts)$val, c(1, 11))
  }
})
