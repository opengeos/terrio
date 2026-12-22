# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

test_that("vector formats (FlatGeobuf, GeoPackage, GeoJSON, Shapefile) round-trip cleanly", {
  pts_df <- data.frame(
    lon = c(-99.13, -103.35, -100.31),
    lat = c(19.43, 20.67, 25.68),
    city = c("CDMX", "GDL", "MTY"),
    pop_m = c(9.2, 1.5, 1.1),
    capital = c(TRUE, FALSE, FALSE),
    rank = 1:3,
    stringsAsFactors = FALSE
  )
  v <- tr_vector(pts_df, crs = "EPSG:4326")
  expect_s3_class(v, "terrio_vect")
  expect_identical(dim(v), c(3L, 4L))
  expect_identical(tr_crs(v)$epsg, 4326L)

  for (ext_fmt in c(".fgb", ".gpkg", ".geojson", ".shp")) {
    tf <- tempfile(fileext = ext_fmt)
    tr_write(v, tf)
    v2 <- tr_vector(tf)
    expect_identical(dim(v2)[1L], 3L)
    df2 <- as.data.frame(v2)
    df2 <- df2[order(df2$rank), , drop = FALSE]
    expect_equal(df2$pop_m, pts_df$pop_m, tolerance = 1e-6)
    unlink(Sys.glob(paste0(tools::file_path_sans_ext(tf), ".*")))
  }

  # Extent filters on a FlatGeobuf file, from a named extent or a `terrio_bounds`
  tf_fgb <- tempfile(fileext = ".fgb")
  on.exit(unlink(tf_fgb), add = TRUE)
  tr_write(v, tf_fgb, driver = "FlatGeobuf")
  v_sub <- tr_vector(tf_fgb, ext = c(xmin = -100, ymin = 19, xmax = -98, ymax = 20))
  expect_identical(dim(v_sub)[1L], 1L)
  expect_identical(as.data.frame(v_sub)$city, "CDMX")

  poly_ext <- tr_bounds(tr_vector("POLYGON ((-100 19, -98 19, -98 20, -100 20, -100 19))", crs = "EPSG:4326"))
  v_sub2 <- tr_vector(tf_fgb, ext = poly_ext)
  expect_identical(as.data.frame(v_sub2)$city, "CDMX")
})

test_that("as_terra S3 generic round-trips rasters/vectors and preserves disk CRS and name overrides", {
  skip_if_not_installed("terra")

  m <- matrix(as.double(1:16), 4, 4, byrow = TRUE)
  r <- tr_raster(m, ext = c(xmin = -100, ymin = 18, xmax = -96, ymax = 22), crs = "EPSG:4326", names = "band_a")
  sr <- as_terra(r)
  expect_s4_class(sr, "SpatRaster")
  expect_identical(names(sr), "band_a")
  r2 <- as_terrio(sr)
  expect_equal(as.matrix(r2), m)

  # Disk fast-path must preserve in-session `tr_assign_crs()` and `names<-` overrides
  tf_tif <- tempfile(fileext = ".tif")
  on.exit(unlink(tf_tif), add = TRUE)
  tr_write(r, tf_tif)
  r_disk <- tr_raster(tf_tif)
  r_disk <- tr_assign_crs(r_disk, "EPSG:3857")
  names(r_disk) <- "elev_override"
  sr_disk <- as_terra(r_disk)
  expect_identical(names(sr_disk), "elev_override")
  expect_match(terra::crs(sr_disk, describe = TRUE)$code, "3857")
  expect_equal(matrix(terra::values(sr_disk), nrow = 4, ncol = 4, byrow = TRUE), m)

  # Eager raster must convert from in-memory handle, not reopen a replaced file
  r_eager <- tr_raster(tf_tif, lazy = FALSE)
  tr_write(tr_raster(m * 10, ext = c(xmin = -100, ymin = 18, xmax = -96, ymax = 22), crs = "EPSG:4326"), tf_tif, overwrite = TRUE)
  expect_equal(matrix(terra::values(as_terra(r_eager)), nrow = 4, ncol = 4, byrow = TRUE), m)

  # Multi-source SpatRaster and NAflag override fall back to values cleanly
  tf_tif2 <- tempfile(fileext = ".tif")
  on.exit(unlink(tf_tif2), add = TRUE)
  tr_write(r, tf_tif2)
  sr_multi <- c(terra::rast(tf_tif), terra::rast(tf_tif2))
  r_multi <- as_terrio(sr_multi)
  expect_identical(dim(r_multi)[3L], 2L)
  sr_na <- terra::rast(tf_tif2)
  terra::NAflag(sr_na) <- 1
  r_na <- as_terrio(sr_na)
  expect_true(is.na(as.numeric(tr_read(r_na))[1L]))

  vp <- tr_vector(data.frame(x = c(-99, -98), y = c(19, 20), val = c(1.5, 2.5)), crs = "EPSG:4326")
  sv <- as_terra(vp)
  expect_s4_class(sv, "SpatVector")
  expect_equal(unname(terra::crds(sv)), cbind(c(-99, -98), c(19, 20)))
  vp2 <- as_terrio(sv)
  expect_equal(as.data.frame(vp2)$val, c(1.5, 2.5))
  expect_identical(as.data.frame(vp2, geometry = "wkt")$geometry, c("POINT (-99 19)", "POINT (-98 20)"))

  expect_error(as_terra(structure(list(), class = "unknown_cls")), "not defined")
})

test_that(".decode_hex_wkb decodes hex WKB strings and missing geometries", {
  wkb <- terrio:::.decode_hex_wkb(c("0101000000000000000000f03f0000000000000040", NA_character_, ""))
  expect_identical(length(wkb), 3L)
  expect_identical(wkb[[2L]], raw(0))
  expect_identical(wkb[[3L]], raw(0))
  v <- terrio:::.vect_from_wkb_and_df(wkb[1L], data.frame(id = 1L), crs = "EPSG:4326")
  expect_identical(as.data.frame(v, geometry = "wkt")$geometry, "POINT (1 2)")
  expect_error(terrio:::.decode_hex_wkb("010"), "Invalid hex WKB")
  expect_error(terrio:::.decode_hex_wkb("01ZZ"), "Invalid hex WKB")
})

test_that("as_sf S3 generic round-trips vector geometries, attributes, CRS, and sf::st_bbox filters", {
  skip_if_not_installed("sf")

  vp <- tr_vector(data.frame(x = c(-99, -98), y = c(19, 20), name = c("a", "b")), crs = "EPSG:4326")
  sfo <- as_sf(vp)
  expect_s3_class(sfo, "sf")
  expect_identical(sf::st_crs(sfo)$epsg, 4326L)
  expect_equal(unname(sf::st_coordinates(sfo)[, c("X", "Y")]), cbind(c(-99, -98), c(19, 20)))
  vp_back <- as_terrio(sfo)
  expect_identical(as.data.frame(vp_back)$name, c("a", "b"))
  expect_identical(as.data.frame(vp_back, geometry = "wkt")$geometry, c("POINT (-99 19)", "POINT (-98 20)"))

  # `tr_vector(ext = ...)` also accepts an `sf::st_bbox` object directly
  tf_fgb <- tempfile(fileext = ".fgb")
  on.exit(unlink(tf_fgb), add = TRUE)
  tr_write(vp, tf_fgb)
  bb_sf <- sf::st_bbox(c(xmin = -99.5, ymin = 18.5, xmax = -98.5, ymax = 19.5), crs = sf::st_crs(4326))
  v_filtered <- tr_vector(tf_fgb, ext = bb_sf)
  expect_identical(as.data.frame(v_filtered)$name, "a")

  expect_error(as_sf(structure(list(), class = "unknown_cls")), "not defined")
})

test_that("Date attributes round-trip across GeoPackage, GeoJSON, and Shapefile", {
  d_vals <- as.Date(c("2024-01-15", "2025-06-30"))
  v_date <- tr_vector(
    data.frame(x = c(-99, -98), y = c(19, 20), recorded = d_vals),
    crs = "EPSG:4326"
  )
  for (ext in c(".gpkg", ".geojson", ".shp")) {
    tf <- tempfile(fileext = ext)
    on.exit(unlink(c(tf, paste0(tools::file_path_sans_ext(tf), ".", c("shx", "dbf", "prj", "cpg")))), add = TRUE)
    tr_write(v_date, tf)
    v_back <- tr_vector(tf)
    got <- as.data.frame(v_back)$recorded
    expect_equal(as.Date(got), d_vals, info = ext)
  }
})

test_that("tr_vector point data.frames build points in core and preserve null geometries", {
  pts <- data.frame(
    x = c(1, NA_real_, NaN, 3),
    y = c(2, 4, 5, NA_real_),
    label = c("a", "b", "c", "d"),
    stringsAsFactors = FALSE
  )
  v <- tr_vector(pts, crs = "EPSG:4326")
  expect_s3_class(v, "terrio_vect")
  expect_identical(dim(v), c(4L, 1L))
  wkt <- as.data.frame(v, geometry = "wkt")$geometry
  expect_identical(is.na(wkt), c(FALSE, TRUE, TRUE, TRUE))
  expect_identical(wkt[1L], "POINT (1 2)")
  expect_true(all(is.finite(as.numeric(tr_bounds(v)))))
  expect_identical(as.data.frame(v)$label, c("a", "b", "c", "d"))
  if (requireNamespace("sf", quietly = TRUE)) {
    s <- as_sf(v)
    expect_identical(nrow(s), 4L)
    expect_identical(as.logical(sf::st_is_empty(s)), c(FALSE, TRUE, TRUE, TRUE))
  }
  expect_false(exists(".encode_point_wkb_le", envir = asNamespace("terrio"), inherits = FALSE))
})

test_that("[.terrio_vect subsets columns natively and preserves Date fields", {
  d_vals <- as.Date(c("2024-01-15", "2025-06-30", NA))
  v <- tr_vector(
    data.frame(
      x = c(-99, -98, -97),
      y = c(19, 20, 21),
      recorded = d_vals,
      count = c(1L, 2L, NA_integer_),
      active = c(TRUE, FALSE, NA),
      label = c("a", "b", "c"),
      stringsAsFactors = FALSE
    ),
    crs = "EPSG:4326"
  )

  rec <- v[, "recorded"]
  expect_identical(names(rec), "recorded")
  expect_identical(dim(rec), c(3L, 1L))
  df_rec <- as.data.frame(rec)
  expect_s3_class(df_rec$recorded, "Date")
  expect_equal(df_rec$recorded, d_vals)
  expect_identical(tr_crs(rec)$epsg, 4326L)

  count <- v[, 2L]
  expect_identical(names(count), "count")
  expect_identical(as.data.frame(count)$count, c(1L, 2L, NA_integer_))

  sub_lgl <- v[, c(TRUE, FALSE, FALSE, TRUE)]
  expect_identical(names(sub_lgl), c("recorded", "label"))
  expect_s3_class(as.data.frame(sub_lgl)$recorded, "Date")

  expect_identical(names(v[, -1L]), c("count", "active", "label"))
  expect_identical(names(v[, -c(1L, 3L)]), c("count", "label"))
  expect_error(v[, c(1L, -2L)], "mix positive and negative")
  expect_error(v[, -5L], "out of range")
  expect_error(v[, 1.9], "finite whole numbers")
  expect_error(v[, c(TRUE, FALSE)], "must have length 1 or 4, not 2")
  expect_error(v[, rep(TRUE, 5L)], "must have length 1 or 4, not 5")
  expect_error(v[, c("count", "count")], "Duplicate field name")
  expect_error(v[, c(1L, 1L)], "Duplicate column index 1 is not allowed")
  expect_error(v[, 5L], "out of bounds")
  expect_identical(names(v[, 0L]), character())
  expect_identical(names(v[, c(0L, 2L)]), "count")
  expect_identical(names(v[, c(0L, -1L)]), c("count", "active", "label"))
  expect_error(v[, 3e9], "within integer range")
  expect_error(v[, -3e9], "within integer range")
  expect_error(v[, "missing"], "Unknown field name")
})

test_that("inline WKT is recognised as core recognises it", {
  v <- tr_vector("POINTZ (1 2 3)", crs = "EPSG:4326")
  expect_identical(dim(v)[1L], 1L)
  expect_error(tr_vector("POINTS_OF_INTEREST.gpkg"))
})

test_that("features without a geometry become empty in as_sf() and are refused by as_terra()", {
  v <- tr_vector(c("POINT (1 2)", NA), attrs = data.frame(id = 1:2), crs = "EPSG:4326")
  expect_identical(is.na(as.data.frame(v, geometry = "wkt")$geometry), c(FALSE, TRUE))
  if (requireNamespace("sf", quietly = TRUE)) {
    s <- as_sf(v)
    expect_identical(nrow(s), 2L)
    expect_identical(s$id, 1:2)
    expect_identical(as.logical(sf::st_is_empty(s)), c(FALSE, TRUE))
  }
  if (requireNamespace("terra", quietly = TRUE)) {
    expect_error(as_terra(v), "without a geometry")
  }
})

test_that("crs is refused for an existing terrio_vect and POSIXlt attributes are written as text", {
  v <- tr_vector("POINT (1 2)", crs = "EPSG:4326")
  expect_error(tr_vector(v, crs = "EPSG:3857"), "tr_assign_crs")
  d <- data.frame(x = 1, y = 2)
  d$timestamp <- as.POSIXlt("2024-01-01 12:00:00", tz = "UTC")
  vd <- tr_vector(d, crs = "EPSG:4326")
  expect_identical(as.data.frame(vd)$timestamp, "2024-01-01 12:00:00")
})

test_that("as.data.frame(geometry =) adds a wkt column only on request", {
  v <- tr_vector(data.frame(x = 1, y = 2, a = "p"), crs = "EPSG:4326")
  expect_false("geometry" %in% names(as.data.frame(v)))
  expect_false("geometry" %in% names(as.data.frame(v, geometry = "none")))
  expect_identical(as.data.frame(v, geometry = "wkt")$geometry, "POINT (1 2)")
})

test_that("as_terrio() of a file-backed SpatRaster with a reassigned CRS keeps that CRS", {
  skip_if_not_installed("terra")
  path <- tempfile(fileext = ".tif")
  r <- tr_raster(matrix(1:4, 2, 2), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:4326")
  tr_write(r, path)
  sr <- terra::rast(path)
  terra::crs(sr) <- "EPSG:3857"
  out <- as_terrio(sr)
  expect_s3_class(out, "terrio_rast")
  expect_identical(tr_crs(out)$epsg, 3857L)
})

test_that("as_terra() makes the cells a dataset mask marks invalid NA, as an eager raster does", {
  skip_if_not_installed("terra")
  path <- tempfile(fileext = ".tif")
  internal <- tempfile(fileext = ".tif")
  msk <- tempfile(fileext = ".tif")
  on.exit(unlink(c(path, paste0(path, ".msk"), internal, msk)))
  ext <- c(xmin = 5e5, ymin = 4e6, xmax = 5e5 + 50, ymax = 4e6 + 40)
  values <- array(as.numeric(1:40), c(4, 5, 2))
  tr_write(tr_raster(values, ext = ext, crs = "EPSG:32631", names = c("a", "b")), path)
  # Without a mask, terra still reads the file.
  expect_false(any(terra::inMemory(as_terra(tr_raster(path)))))

  valid <- matrix(255, 4, 5)
  valid[1, 2] <- 0
  valid[4, 5] <- 0
  tr_write(tr_raster(valid, ext = ext, datatype = "uint8"), msk)
  file.rename(msk, paste0(path, ".msk"))
  tr_write(tr_raster(path), internal)
  masked <- values
  masked[valid == 0] <- NA
  for (file in c(path, internal)) {
    r <- tr_raster(file)
    sr <- as_terra(r)
    expect_identical(unname(terra::as.array(sr)), masked)
    expect_identical(names(sr), names(r))
    expect_identical(unname(terra::values(sr)) + 0, unname(terra::values(as_terra(tr_raster(file, lazy = FALSE)))))
  }

  # A mask valid throughout leaves the file to terra.
  tr_write(tr_raster(matrix(255, 4, 5), ext = ext, datatype = "uint8"), msk)
  all_valid <- tempfile(fileext = ".tif")
  on.exit(unlink(c(all_valid, paste0(all_valid, ".msk"))), add = TRUE)
  tr_write(tr_raster(values, ext = ext, crs = "EPSG:32631"), all_valid)
  file.rename(msk, paste0(all_valid, ".msk"))
  sr <- as_terra(tr_raster(all_valid))
  expect_false(any(terra::inMemory(sr)))
  expect_identical(unname(terra::as.array(sr)), values)
})

test_that("as_terra() orders the mask of a south-up file as terra orders its rows", {
  skip_if_not_installed("terra")
  skip_if_not_installed("sf")
  path <- tempfile(fileext = ".tif")
  south_up <- tempfile(fileext = ".tif")
  msk <- tempfile(fileext = ".tif")
  on.exit(unlink(c(path, south_up, paste0(south_up, ".msk"), msk)))
  cells <- matrix(as.numeric(1:20), 4, 5)
  valid <- matrix(255, 4, 5)
  valid[1, 2] <- 0
  valid[4, 5] <- 0
  tr_write(tr_raster(cells, crs = "EPSG:32631", ext = c(xmin = 5e5, ymin = 4e6, xmax = 5e5 + 50, ymax = 4e6 + 40)), path)
  sf::gdal_utils("translate", path, south_up, options = c("-a_ullr", "500000", "4000000", "500050", "4000040"))
  tr_write(tr_raster(valid, datatype = "uint8"), msk)
  file.rename(msk, paste0(south_up, ".msk"))
  sr <- as_terra(tr_raster(south_up))
  expect_identical(unname(terra::as.array(sr))[, , 1], ifelse(valid == 0, NA, cells)[4:1, ])
  expect_equal(as.vector(terra::ext(sr)), c(xmin = 5e5, xmax = 5e5 + 50, ymin = 4e6, ymax = 4e6 + 40))
})
