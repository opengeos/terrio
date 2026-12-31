# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

test_that("tr_clip_vector() clips points, lines (preserving Z), and polygons by ext", {
  pts <- tr_vector(
    c("POINT (1 1)", "POINT (5 5)", "POINT (12 12)"),
    attrs = data.frame(id = 1:3, label = c("a", "b", "c")),
    crs = "EPSG:32610"
  )
  c_pts <- tr_clip_vector(pts, ext = c(xmin = 0, ymin = 0, xmax = 6, ymax = 6))
  expect_s3_class(c_pts, "terrio_vect")
  expect_identical(dim(c_pts), c(2L, 2L))
  expect_identical(as.data.frame(c_pts)$id, c(1L, 2L))
  expect_identical(tr_crs(c_pts)$epsg, 32610L)

  ln <- tr_vector("LINESTRING Z (0 5 0, 10 5 100)", crs = "EPSG:32610")
  c_ln <- tr_clip_vector(ln, ext = c(xmin = 2, ymin = 0, xmax = 8, ymax = 10))
  expect_identical(dim(c_ln)[1L], 1L)
  expect_equal(as.numeric(tr_bounds(c_ln)), c(2, 5, 8, 5), tolerance = 1e-9)

  poly <- tr_vector("POLYGON ((0 0, 10 0, 10 10, 0 10, 0 0))", crs = "EPSG:32610")
  c_poly <- tr_clip_vector(poly, ext = tr_bounds(c(xmin = 2, ymin = 2, xmax = 8, ymax = 8)))
  expect_equal(as.numeric(tr_bounds(c_poly)), c(2, 2, 8, 8), tolerance = 1e-9)
})

test_that("tr_clip_vector() supports geometry, raster/vector like templates, and crs", {
  v <- tr_vector("POLYGON ((0 0, 10 0, 10 10, 0 10, 0 0))", crs = "EPSG:4326")
  c_wkt <- tr_clip_vector(v, geometry = "POLYGON ((1 1, 5 1, 5 5, 1 5, 1 1))")
  expect_equal(as.numeric(tr_bounds(c_wkt)), c(1, 1, 5, 5), tolerance = 1e-9)

  tmpl_poly <- tr_vector("POLYGON ((2 3, 6 3, 6 7, 2 7, 2 3))", crs = "EPSG:4326")
  c_gv <- tr_clip_vector(v, geometry = tmpl_poly)
  expect_equal(as.numeric(tr_bounds(c_gv)), c(2, 3, 6, 7), tolerance = 1e-9)

  tf_tif <- tempfile(fileext = ".tif")
  on.exit(unlink(tf_tif), add = TRUE)
  r <- tr_raster(matrix(1:9, 3, 3), ext = c(xmin = 2, ymin = 2, xmax = 5, ymax = 5), crs = "EPSG:4326")
  tr_write(r, tf_tif)
  expect_equal(as.numeric(tr_bounds(tr_clip_vector(v, like = r))), c(2, 2, 5, 5), tolerance = 1e-9)
  expect_equal(as.numeric(tr_bounds(tr_clip_vector(v, like = tf_tif))), c(2, 2, 5, 5), tolerance = 1e-9)
  expect_equal(
    as.numeric(tr_bounds(tr_clip_vector(v, like = "POLYGON ((1 1, 5 1, 5 5, 1 5, 1 1))"))),
    c(1, 1, 5, 5),
    tolerance = 1e-9
  )

  # Cross-CRS ext: clip UTM zone 10N polygon using WGS84 bbox without reprojecting input
  utm_box <- tr_vector(
    "POLYGON ((500000 4000000, 501000 4000000, 501000 4001000, 500000 4001000, 500000 4000000))",
    crs = "EPSG:32610"
  )
  wgs_poly <- tr_to_crs(
    tr_vector("POLYGON ((500200 4000200, 500800 4000200, 500800 4000800, 500200 4000800, 500200 4000200))", crs = "EPSG:32610"),
    "EPSG:4326"
  )
  wgs_ext <- tr_bounds(wgs_poly)
  c_utm <- tr_clip_vector(utm_box, ext = wgs_ext, crs = "EPSG:4326")
  expect_identical(tr_crs(c_utm)$epsg, 32610L)
  expect_equal(as.numeric(tr_bounds(c_utm)), c(500200, 4000200, 500800, 4000800), tolerance = 1.0)

  # CRS-bearing ext (terrio_vect, terrio_rast, sf-style bbox) preserves its CRS when crs = NULL
  # on both in-memory and path-backed x, and rejects conflicting explicit crs
  utm_fgb <- tempfile(fileext = ".fgb")
  on.exit(unlink(utm_fgb), add = TRUE)
  tr_write(utm_box, utm_fgb)
  wgs_rast <- tr_raster(matrix(1:4, 2, 2), ext = wgs_ext, crs = "EPSG:4326")
  sf_bbox <- structure(
    c(xmin = wgs_ext[["xmin"]], ymin = wgs_ext[["ymin"]], xmax = wgs_ext[["xmax"]], ymax = wgs_ext[["ymax"]]),
    class = "bbox",
    crs = structure(list(input = "EPSG:4326", wkt = tr_crs("EPSG:4326")$wkt), class = "crs")
  )
  expect_equal(as.numeric(tr_bounds(tr_clip_vector(utm_box, ext = wgs_poly))), c(500200, 4000200, 500800, 4000800), tolerance = 1.0)
  expect_equal(as.numeric(tr_bounds(tr_clip_vector(utm_fgb, ext = wgs_rast))), c(500200, 4000200, 500800, 4000800), tolerance = 1.0)
  expect_equal(as.numeric(tr_bounds(tr_clip_vector(utm_fgb, ext = sf_bbox))), c(500200, 4000200, 500800, 4000800), tolerance = 1.0)
  expect_error(tr_clip_vector(utm_box, ext = wgs_rast, crs = "EPSG:3857"), "different CRS")

  # WKT-only engineering CRS on ext passes when crs supplies the same WKT, and file-path geometry works
  eng_wkt <- 'LOCAL_CS["Local",UNIT["metre",1]]'
  eng_v <- tr_vector("POLYGON ((0 0, 10 0, 10 10, 0 10, 0 0))", crs = eng_wkt)
  eng_ext_r <- tr_raster(matrix(1:4, 2, 2), ext = c(xmin = 2, ymin = 2, xmax = 6, ymax = 6), crs = eng_wkt)
  expect_equal(as.numeric(tr_bounds(tr_clip_vector(eng_v, ext = eng_ext_r, crs = eng_wkt))), c(2, 2, 6, 6), tolerance = 1e-9)

  geom_fgb <- tempfile(fileext = ".fgb")
  on.exit(unlink(geom_fgb), add = TRUE)
  tr_write(tmpl_poly, geom_fgb)
  expect_equal(as.numeric(tr_bounds(tr_clip_vector(v, geometry = geom_fgb))), c(2, 3, 6, 7), tolerance = 1e-9)
})

test_that("tr_clip_vector() handles like_layer, like_where, like_sql, warnings, and spatial filter", {
  gpkg <- tempfile(fileext = ".gpkg")
  on.exit(unlink(gpkg), add = TRUE)
  l1 <- tr_vector("POLYGON ((0 0, 4 0, 4 4, 0 4, 0 0))", attrs = data.frame(kind = "keep"), crs = "EPSG:4326", layer = "a")
  l2 <- tr_vector(
    c("POLYGON ((1 1, 5 1, 5 5, 1 5, 1 1))", "POLYGON ((8 8, 9 8, 9 9, 8 9, 8 8))"),
    attrs = data.frame(kind = c("keep", "drop")),
    crs = "EPSG:4326",
    layer = "b"
  )
  tr_write(l1, gpkg)
  tr_write(l2, gpkg, overwrite = TRUE)

  big <- tr_vector("POLYGON ((0 0, 10 0, 10 10, 0 10, 0 0))", crs = "EPSG:4326")
  c_where <- tr_clip_vector(big, like = gpkg, like_layer = "b", like_where = "kind = 'keep'")
  expect_equal(as.numeric(tr_bounds(c_where)), c(1, 1, 5, 5), tolerance = 1e-9)

  c_sql <- tr_clip_vector(big, like = gpkg, like_sql = "SELECT * FROM b WHERE kind = 'drop'")
  expect_equal(as.numeric(tr_bounds(c_sql)), c(8, 8, 9, 9), tolerance = 1e-9)

  # Mixed-geometry template skips non-polygonal features with an R warning
  mixed <- tr_vector(
    c("POINT (2 2)", "POLYGON ((1 1, 3 1, 3 3, 1 3, 1 1))"),
    attrs = data.frame(id = 1:2),
    crs = "EPSG:4326"
  )
  expect_warning(
    c_mix <- tr_clip_vector(big, like = mixed),
    "non-polygonal geometry"
  )
  expect_equal(as.numeric(tr_bounds(c_mix)), c(1, 1, 3, 3), tolerance = 1e-9)

  # Local FlatGeobuf path uses spatial filter so far-away invalid polygons are not read
  fgb <- tempfile(fileext = ".fgb")
  on.exit(unlink(fgb), add = TRUE)
  fgb_v <- tr_vector(
    c(
      "POLYGON ((0 0, 4 0, 4 4, 0 4, 0 0))",
      "POLYGON ((100 100, 110 110, 100 110, 110 100, 100 100))"
    ),
    attrs = data.frame(id = 1:2),
    crs = "EPSG:4326"
  )
  tr_write(fgb_v, fgb)
  c_fgb <- tr_clip_vector(fgb, ext = c(xmin = 1, ymin = 1, xmax = 3, ymax = 3))
  expect_identical(as.data.frame(c_fgb)$id, 1L)
  expect_equal(as.numeric(tr_bounds(c_fgb)), c(1, 1, 3, 3), tolerance = 1e-9)
  # When the clip region carries a CRS, the full file is read first and the invalid polygon errors
  expect_error(tr_clip_vector(fgb, ext = c(xmin = 1, ymin = 1, xmax = 3, ymax = 3), crs = "EPSG:4326"))
})

test_that("tr_clip_vector() preserves whitespace layer names, multi-layer geometry selection, and geometry CRS checks", {
  gpkg <- tempfile(fileext = ".gpkg")
  on.exit(unlink(gpkg), add = TRUE)
  tr_write(tr_vector("POLYGON ((0 0, 2 0, 2 2, 0 2, 0 0))", crs = "EPSG:4326", layer = "mask"), gpkg)
  tr_polygonize(
    tr_raster(matrix(1L, 1, 1), ext = c(xmin = 3, ymin = 3, xmax = 6, ymax = 6), crs = "EPSG:4326", datatype = "int16"),
    dst = gpkg,
    layer_name = " mask ",
    append = TRUE
  )

  big <- tr_vector("POLYGON ((0 0, 10 0, 10 10, 0 10, 0 0))", crs = "EPSG:4326")
  expect_equal(as.numeric(tr_bounds(tr_clip_vector(big, like = gpkg, like_layer = "mask"))), c(0, 0, 2, 2), tolerance = 1e-9)
  expect_equal(as.numeric(tr_bounds(tr_clip_vector(big, like = gpkg, like_layer = " mask "))), c(3, 3, 6, 6), tolerance = 1e-9)
  expect_equal(
    as.numeric(tr_bounds(tr_clip_vector(gpkg, layer = " mask ", ext = c(xmin = 4, ymin = 4, xmax = 5, ymax = 5)))),
    c(4, 4, 5, 5),
    tolerance = 1e-9
  )

  # Multi-layer geometry requires layer selection; once selected, active layer is validated
  multi_v <- tr_vector(gpkg)
  expect_error(tr_clip_vector(big, geometry = multi_v), "layers")
  sel_mask <- tr_vector(gpkg, layer = " mask ")
  expect_equal(as.numeric(tr_bounds(tr_clip_vector(big, geometry = sel_mask))), c(3, 3, 6, 6), tolerance = 1e-9)

  # Conflicting explicit crs vs geometry's own CRS errors instead of silent reinterpretation
  expect_error(tr_clip_vector(big, geometry = sel_mask, crs = "EPSG:3857"), "different CRS")
  expect_equal(as.numeric(tr_bounds(tr_clip_vector(big, geometry = sel_mask, crs = "EPSG:4326"))), c(3, 3, 6, 6), tolerance = 1e-9)
})

test_that("tr_clip_vector() preserves CRS of character-backed wk::wkt() objects", {
  skip_if_not_installed("wk")
  utm_box <- tr_vector(
    "POLYGON ((500000 4000000, 501000 4000000, 501000 4001000, 500000 4001000, 500000 4000000))",
    crs = "EPSG:32610"
  )
  wgs_clip_v <- tr_to_crs(
    tr_vector("POLYGON ((500200 4000200, 500800 4000200, 500800 4000800, 500200 4000800, 500200 4000200))", crs = "EPSG:32610"),
    "EPSG:4326"
  )
  wgs_wkt <- wk::as_wkt(wk::as_wkb(wgs_clip_v))
  expect_identical(tr_crs(tr_clip_vector(wgs_wkt, ext = tr_bounds(wgs_clip_v)))$epsg, 4326L)

  c_geom <- tr_clip_vector(utm_box, geometry = wgs_wkt)
  expect_identical(tr_crs(c_geom)$epsg, 32610L)
  expect_equal(as.numeric(tr_bounds(c_geom)), c(500200, 4000200, 500800, 4000800), tolerance = 1.0)

  c_like <- tr_clip_vector(utm_box, like = wgs_wkt)
  expect_identical(tr_crs(c_like)$epsg, 32610L)
  expect_equal(as.numeric(tr_bounds(c_like)), c(500200, 4000200, 500800, 4000800), tolerance = 1.0)
})

test_that("tr_clip_vector() validates conflicting or missing arguments", {
  v <- tr_vector("POLYGON ((0 0, 4 0, 4 4, 0 4, 0 0))", crs = "EPSG:4326")
  expect_error(tr_clip_vector(v), "exactly one")
  expect_error(
    tr_clip_vector(v, ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), geometry = "POLYGON ((0 0, 1 0, 1 1, 0 1, 0 0))"),
    "exactly one"
  )
  expect_error(tr_clip_vector(v, like = v, crs = "EPSG:4326"), "apply|applies only")
  expect_error(
    tr_clip_vector(v, like = v, like_where = "1 = 1", like_sql = "SELECT * FROM layer"),
    "mutually exclusive"
  )
  expect_error(
    tr_clip_vector(v, ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), like_layer = "a"),
    "require"
  )

  # Preflight option checks reject conflicting options before opening malformed dataset paths
  bad_json <- tempfile(fileext = ".geojson")
  on.exit(unlink(bad_json), add = TRUE)
  writeLines("{not valid geojson", bad_json)
  expect_error(
    tr_clip_vector(v, ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), geometry = bad_json),
    "exactly one"
  )
  expect_error(
    tr_clip_vector(v, like = bad_json, like_where = "1 = 1", like_sql = "SELECT * FROM layer"),
    "mutually exclusive"
  )
  expect_error(
    tr_clip_vector(bad_json, like = bad_json, crs = "EPSG:4326"),
    "applies only"
  )
  expect_error(
    tr_clip_vector(bad_json, ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), like_where = "1 = 1"),
    "require"
  )
})
