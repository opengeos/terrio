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
  v <- tr_vect(pts_df, crs = "EPSG:4326")
  expect_s3_class(v, "terrio_vect")
  expect_identical(dim(v), c(3L, 4L))
  expect_identical(tr_crs(v)$epsg, 4326L)

  for (ext_fmt in c(".fgb", ".gpkg", ".geojson", ".shp")) {
    tf <- tempfile(fileext = ext_fmt)
    tr_write(v, tf)
    v2 <- tr_vect(tf)
    expect_identical(dim(v2)[1L], 3L)
    df2 <- as.data.frame(v2)
    df2 <- df2[order(df2$rank), , drop = FALSE]
    expect_equal(df2$pop_m, pts_df$pop_m, tolerance = 1e-6)
    unlink(Sys.glob(paste0(tools::file_path_sans_ext(tf), ".*")))
  }

  # Remote SparseFile FlatGeobuf streaming with standardized `ext = c(xmin, xmax, ymin, ymax)`
  fgb_raw <- tr_write_bytes(v, "cities.fgb", driver = "FlatGeobuf")
  fetch_cb <- function(off, len) {
    s1 <- as.integer(off) + 1L
    s2 <- min(length(fgb_raw), as.integer(off + len))
    fgb_raw[s1:s2]
  }
  v_sub <- tr_vect(
    "https://example.invalid/cities.fgb",
    ext = c(xmin = -100, ymin = 19, xmax = -98, ymax = 20),
    fetch_fn = fetch_cb,
    file_size = length(fgb_raw)
  )
  expect_identical(dim(v_sub)[1L], 1L)
  expect_identical(as.data.frame(v_sub)$city, "CDMX")

  # Also accepts a `terrio_ext` object directly
  poly_ext <- tr_ext(tr_vect("POLYGON ((-100 19, -98 19, -98 20, -100 20, -100 19))", crs = "EPSG:4326"))
  v_sub2 <- tr_vect(
    "https://example.invalid/cities.fgb",
    ext = poly_ext,
    fetch_fn = fetch_cb,
    file_size = length(fgb_raw)
  )
  expect_identical(as.data.frame(v_sub2)$city, "CDMX")
})

test_that("wk S3 bridge round-trips WKB geometries and CRS", {
  skip_if_not_installed("wk")

  v <- tr_vect("LINESTRING (-100 19, -99 20)", crs = "EPSG:4326")
  w <- wk::as_wkb(v)
  expect_s3_class(w, "wk_wkb")
  expect_false(is.null(wk::wk_crs(v)))
  v_back <- as_terrio(w)
  expect_identical(dim(v_back)[1L], 1L)
  expect_identical(tr_crs(v_back)$epsg, 4326L)
})

test_that("as_terra S3 generic round-trips rasters/vectors and preserves disk CRS and name overrides", {
  skip_if_not_installed("terra")

  m <- matrix(as.double(1:16), 4, 4, byrow = TRUE)
  r <- tr_rast(m, ext = c(xmin = -100, ymin = 18, xmax = -96, ymax = 22), crs = "EPSG:4326", names = "band_a")
  sr <- as_terra(r)
  expect_s4_class(sr, "SpatRaster")
  expect_identical(names(sr), "band_a")
  r2 <- as_terrio(sr)
  expect_equal(as.matrix(r2, wide = TRUE), m)

  # Disk fast-path must preserve in-session `tr_crs<-` and `names<-` overrides
  tf_tif <- tempfile(fileext = ".tif")
  on.exit(unlink(tf_tif), add = TRUE)
  tr_write(r, tf_tif)
  r_disk <- tr_rast(tf_tif)
  tr_crs(r_disk) <- "EPSG:3857"
  names(r_disk) <- "elev_override"
  sr_disk <- as_terra(r_disk)
  expect_identical(names(sr_disk), "elev_override")
  expect_match(terra::crs(sr_disk, describe = TRUE)$code, "3857")
  expect_equal(matrix(terra::values(sr_disk), nrow = 4, ncol = 4, byrow = TRUE), m)

  vp <- tr_vect(data.frame(x = c(-99, -98), y = c(19, 20), val = c(1.5, 2.5)), crs = "EPSG:4326")
  sv <- as_terra(vp)
  expect_s4_class(sv, "SpatVector")
  vp2 <- as_terrio(sv)
  expect_equal(as.data.frame(vp2)$val, c(1.5, 2.5))

  expect_error(as_terra(structure(list(), class = "unknown_cls")), "not defined")
})

test_that("as_sf S3 generic round-trips vector geometries, attributes, CRS, and sf::st_bbox filters", {
  skip_if_not_installed("sf")

  vp <- tr_vect(data.frame(x = c(-99, -98), y = c(19, 20), name = c("a", "b")), crs = "EPSG:4326")
  sfo <- as_sf(vp)
  expect_s3_class(sfo, "sf")
  expect_identical(sf::st_crs(sfo)$epsg, 4326L)
  vp_back <- as_terrio(sfo)
  expect_identical(as.data.frame(vp_back)$name, c("a", "b"))

  # `tr_vect(ext = ...)` also accepts an `sf::st_bbox` object directly
  tf_fgb <- tempfile(fileext = ".fgb")
  on.exit(unlink(tf_fgb), add = TRUE)
  tr_write(vp, tf_fgb)
  bb_sf <- sf::st_bbox(c(xmin = -99.5, ymin = 18.5, xmax = -98.5, ymax = 19.5), crs = sf::st_crs(4326))
  v_filtered <- tr_vect(tf_fgb, ext = bb_sf)
  expect_identical(as.data.frame(v_filtered)$name, "a")

  expect_error(as_sf(structure(list(), class = "unknown_cls")), "not defined")
})
