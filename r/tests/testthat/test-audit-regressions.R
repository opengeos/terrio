# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

test_that("integer rasters (uint8, uint16, int16) and float -9999 preserve exact NA semantics", {
  for (dt in c("uint8", "uint16", "int16")) {
    m <- matrix(c(0, NA, 10, 42), nrow = 2, ncol = 2, byrow = TRUE)
    r <- tr_rast(m, ext = c(0, 2, 0, 2), crs = "EPSG:4326", data_type = dt)
    out <- as.matrix(r, wide = TRUE)
    expect_equal(out[1, 1], 0)
    expect_true(is.na(out[1, 2]))
    expect_equal(out[2, 1], 10)
    expect_equal(out[2, 2], 42)
  }

  # Polygon masking on uint8 raster masks outside pixels to NA without corrupting valid 0s
  m_u8 <- matrix(0, nrow = 6, ncol = 6)
  m_u8[3:4, 3:4] <- 100
  r_u8 <- tr_rast(m_u8, ext = c(0, 6, 0, 6), crs = "EPSG:4326", data_type = "uint8")
  tri <- tr_vect("POLYGON ((1 1, 5 1, 5 5, 1 1))", crs = "EPSG:4326")
  masked <- tr_crop(r_u8, tri, mask = TRUE)
  vals <- tr_values(masked)
  expect_true(anyNA(vals))
  expect_true(any(vals == 0, na.rm = TRUE))

  # Legitimate -9999 measurement in float64 raster is preserved when nodata is unset
  m_f <- matrix(c(-9999, NA, 1.5, 2.5), nrow = 2, ncol = 2, byrow = TRUE)
  r_f <- tr_rast(m_f, ext = c(0, 2, 0, 2), crs = "EPSG:4326")
  out_f <- as.matrix(r_f, wide = TRUE)
  expect_equal(out_f[1, 1], -9999)
  expect_true(is.na(out_f[1, 2]))
})

test_that("copy-on-modify semantics hold for names<-, tr_crs<-, and cube tr_slice/tr_isel/aperm", {
  r1 <- tr_rast(matrix(1:9, 3, 3), ext = c(0, 3, 0, 3), crs = "EPSG:4326", names = "orig")
  r2 <- r1
  names(r2) <- "modified"
  tr_crs(r2) <- "EPSG:3857"

  expect_identical(names(r1), "orig")
  expect_identical(names(r2), "modified")
  expect_identical(tr_crs(r1)$epsg, 4326L)
  expect_identical(tr_crs(r2)$epsg, 3857L)

  # Cube slicing does not mutate original cube
  arr <- array(as.double(1:60), dim = c(3, 4, 5))
  rc <- tr_rast(arr, ext = c(0, 4, 0, 3), crs = "EPSG:4326")
  zdir <- tempfile(fileext = ".zarr")
  on.exit(unlink(zdir, recursive = TRUE), add = TRUE)
  tr_write(rc, zdir, driver = "Zarr")

  cb <- tr_cube(zdir)
  orig_shape <- dim(cb)
  s1 <- tr_slice(cb, 1L, start = 2L, count = 2L)
  s2 <- tr_isel(cb, 1L, index = 1L)
  s3 <- aperm(cb)

  expect_identical(dim(cb), orig_shape)
  expect_equal(dim(s1)[1L], 2L)
  expect_identical(length(dim(s2)), length(orig_shape) - 1L)
  expect_identical(dim(s3), rev(orig_shape))
})

test_that("non-point tr_sample errors cleanly, NA points align, and 0-feature vectors work", {
  r <- tr_rast(matrix(as.double(1:16), 4, 4, byrow = TRUE),
               ext = c(0, 4, 0, 4), crs = "EPSG:4326", names = "b1")
  line_v <- tr_vect("LINESTRING (0.5 0.5, 3.5 3.5)", crs = "EPSG:4326")
  expect_error(tr_sample(r, line_v), "Point")

  pts_na <- tr_vect(
    data.frame(x = c(0.5, NA, 3.5), y = c(3.5, NA, 0.5), id = 1:3),
    crs = "EPSG:4326"
  )
  smp <- tr_sample(r, pts_na, bind = TRUE)
  expect_identical(nrow(smp), 3L)
  expect_equal(smp$b1[1L], 1)
  expect_true(is.na(smp$b1[2L]))
  expect_equal(smp$b1[3L], 16)

  # Empty 0-feature vector layer
  v_empty <- pts_na[integer(0)]
  expect_identical(dim(v_empty), c(0L, 1L))
  expect_identical(nrow(as.data.frame(v_empty)), 0L)
  expect_identical(length(tr_wkb(v_empty)), 0L)
  expect_identical(length(tr_wkt(v_empty)), 0L)
  if (requireNamespace("nanoarrow", quietly = TRUE)) {
    df_arr <- as.data.frame(tr_arrow_stream(v_empty))
    expect_identical(nrow(df_arr), 0L)
  }
})

test_that("remote Zarr SparseObjects streaming and SpatRaster band-subset bridge work", {
  r <- tr_rast(matrix(as.double(1:16), 4, 4, byrow = TRUE),
               ext = c(0, 4, 0, 4), crs = "EPSG:4326")
  zdir <- tempfile(fileext = ".zarr")
  on.exit(unlink(zdir, recursive = TRUE), add = TRUE)
  tr_write(r, zdir, driver = "Zarr")

  mock_fetch <- function(key, kind, off, len) {
    p <- file.path(zdir, key)
    if (!file.exists(p) || dir.exists(p)) return(NULL)
    bytes <- readBin(p, "raw", n = file.info(p)$size)
    if (identical(kind, "at")) {
      s1 <- floor(off) + 1
      if (s1 > length(bytes)) return(raw(0))
      return(bytes[seq.int(s1, min(length(bytes), floor(off + len)))])
    }
    bytes
  }
  rz <- tr_rast_zarr_remote("https://example.invalid/test.zarr", fetch_obj_fn = mock_fetch)
  expect_identical(dim(rz), c(4L, 4L, 1L))
  expect_equal(as.matrix(rz, wide = TRUE), matrix(as.double(1:16), 4, 4, byrow = TRUE))

  # SpatRaster band subset from disk file does not accidentally return all bands
  if (requireNamespace("terra", quietly = TRUE)) {
    tf <- tempfile(fileext = ".tif")
    on.exit(unlink(tf), add = TRUE)
    r2b <- tr_rast(array(as.double(1:32), dim = c(4, 4, 2)),
                   ext = c(0, 4, 0, 4), crs = "EPSG:4326", names = c("a", "b"))
    tr_write(r2b, tf)
    sr_b2 <- terra::rast(tf)[[2L]]
    back_b2 <- as_terrio(sr_b2)
    expect_identical(dim(back_b2), c(4L, 4L, 1L))
    expect_identical(names(back_b2), "b")
  }

  # tr_drivers(available = TRUE) excludes unavailable drivers
  drv <- tr_drivers()
  expect_true(all(drv$read | drv$write))
})

test_that("PR review regressions: zonal sd, cube slice/self-overwrite, rasterize update, masked crop, and lazy overrides", {
  # 1. tr_zonal default `sd` (unweighted & area-weighted & raster-weighted)
  r <- tr_rast(matrix(as.double(1:16), 4, 4, byrow = TRUE), ext = c(0, 4, 0, 4), crs = "EPSG:4326")
  poly <- tr_vect("POLYGON ((0 0, 2 0, 2 2, 0 2, 0 0))", crs = "EPSG:4326")
  z_unw <- tr_zonal(r, poly, stats = c("mean", "sd"), weights = "none")
  expect_true(all(is.finite(c(z_unw[[1L]], z_unw[[2L]]))))
  z_area <- tr_zonal(r, poly, stats = c("mean", "sd"), weights = "area")
  expect_true(all(is.finite(c(z_area[[1L]], z_area[[2L]]))))
  w_rast <- tr_rast(matrix(1.0, 4, 4), ext = c(0, 4, 0, 4), crs = "EPSG:4326")
  z_wr <- tr_zonal(r, poly, stats = c("mean", "sd"), weights = "none", weight_rast = w_rast, touches = TRUE)
  expect_true(all(is.finite(c(z_wr[[1L]], z_wr[[2L]]))))

  # 2. Lazy Zarr self-overwrite & sliced TrCube export preserve data
  z_self <- tempfile(fileext = ".zarr")
  z_sliced <- tempfile(fileext = ".zarr")
  on.exit(unlink(c(z_self, z_sliced), recursive = TRUE), add = TRUE)
  tr_write(r, z_self, driver = "Zarr")

  cb <- tr_cube(z_self)
  tr_write(cb, z_self, overwrite = TRUE)
  expect_equal(as.numeric(as.array(tr_cube(z_self))), as.numeric(as.array(cb)))

  cb_sub <- tr_slice(tr_cube(z_self), 1L, 2L, 2L)
  tr_write(cb_sub, z_sliced)
  expect_equal(dim(tr_cube(z_sliced)), c(2L, 4L))
  expect_equal(as.array(tr_cube(z_sliced)), as.array(cb_sub))

  # 3. tr_rasterize(..., update = TRUE) burns onto existing template without error
  r_burned <- tr_rasterize(poly, r, burn = 99.0, update = TRUE)
  m_burned <- as.matrix(r_burned, wide = TRUE)
  expect_true(any(m_burned == 99.0))
  expect_true(any(m_burned != 99.0))

  # 4. tr_project_xy preserves leading non-coordinate columns in data.frame
  df_in <- data.frame(id = 7L, x = -99.1332, y = 19.4326, tag = "cdmx", stringsAsFactors = FALSE)
  df_prj <- tr_project_xy(df_in, "EPSG:4326", "EPSG:3857")
  expect_identical(df_prj$id, 7L)
  expect_identical(df_prj$tag, "cdmx")
  expect_gt(abs(df_prj$x), 1e6)

  # 5. Masked crop on uint8 raster without nodata preserves interior 255 while masking outside cells to NA
  m_u8 <- matrix(c(255, 255, 10, 10), nrow = 2, ncol = 2, byrow = TRUE)
  r_u8 <- tr_rast(m_u8, ext = c(0, 2, 0, 2), crs = "EPSG:4326", data_type = "uint8")
  top_poly <- tr_vect("POLYGON ((0 1, 2 1, 2 2, 0 2, 0 1))", crs = "EPSG:4326")
  # L-shaped polygon covering (row 1, col 1 == 255) and leaving (row 2, col 2 == 10) outside
  l_poly <- tr_vect("POLYGON ((0 0, 1 0, 1 1, 2 1, 2 2, 0 2, 0 0))", crs = "EPSG:4326")
  r_masked <- tr_crop(r_u8, l_poly, mask = TRUE)
  mat_masked <- as.matrix(r_masked, wide = TRUE)
  expect_equal(mat_masked[1, 1], 255)
  expect_true(is.na(mat_masked[2, 2]))
  expect_false(is.na( top_poly |> (\(p) tr_crop(r_u8, p, mask = TRUE) |> as.matrix(wide = TRUE))() )[1, 1])

  # 6. Singleton 1-row as.matrix(..., wide = TRUE), empty band rejection, and lazy CRS override keeping overviews
  r_1row <- tr_rast(matrix(as.double(1:3), nrow = 1, ncol = 3), crs = "EPSG:4326")
  expect_identical(dim(as.matrix(r_1row, wide = TRUE)), c(1L, 3L))
  expect_error(r_1row[integer(0)], "non-empty")

  tf_cog <- tempfile(fileext = ".tif")
  on.exit(unlink(tf_cog), add = TRUE)
  r_big <- tr_rast(matrix(as.double(seq_len(128L * 128L)), 128L, 128L), ext = c(0, 128, 0, 128), crs = "EPSG:4326")
  tr_write(r_big, tf_cog, cog = TRUE, tile_size = 64L, overviews = 2L)
  r_lazy <- tr_rast(tf_cog)
  expect_gte(nrow(tr_overviews(r_lazy)), 1L)
  tr_crs(r_lazy) <- "EPSG:3857"
  names(r_lazy) <- "elev_renamed"
  w_ov0 <- tr_window(r_lazy, 0L, 0L, 16L, 16L, overview = 0L)
  expect_identical(dim(w_ov0), c(16L, 16L, 1L))
  expect_identical(names(w_ov0), "elev_renamed")
  expect_identical(tr_crs(w_ov0)$epsg, 3857L)
  expect_identical(tr_info(r_lazy, stats = FALSE)$bands$description, "elev_renamed")

  # 7. GeoJSON bbox + skip/max_features filtering and Arrow duplicate column / timestamp precision
  gj <- '{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"id":1},"geometry":{"type":"Point","coordinates":[0,0]}},{"type":"Feature","properties":{"id":2},"geometry":{"type":"Point","coordinates":[0.5,0.5]}},{"type":"Feature","properties":{"id":3},"geometry":{"type":"Point","coordinates":[10,10]}}]}'
  tf_gj <- tempfile(fileext = ".geojson")
  on.exit(unlink(tf_gj), add = TRUE)
  writeLines(gj, tf_gj)
  v_gj <- tr_vect(tf_gj, bbox = c(-1, -1, 1, 1), skip = 1L, max_features = 1L)
  expect_identical(nrow(v_gj), 1L)
  expect_equal(as.data.frame(v_gj)$id, 2)

  # Vector view state (skip / max_features / bbox) survives RDS serialization round-trip
  tf_rds <- tempfile(fileext = ".rds")
  on.exit(unlink(tf_rds), add = TRUE)
  saveRDS(v_gj, tf_rds)
  v_gj_rds <- readRDS(tf_rds)
  expect_identical(nrow(v_gj_rds), 1L)
  expect_equal(as.data.frame(v_gj_rds)$id, 2)

  # as.data.frame(..., geom = "wkt") does not clobber an existing "geometry" attribute column
  v_gattr <- tr_vect("POINT (1 2)", attrs = data.frame(geometry = "attr_label", stringsAsFactors = FALSE), crs = "EPSG:4326")
  df_gattr <- as.data.frame(v_gattr, geom = "wkt")
  expect_identical(df_gattr$geometry, "attr_label")
  expect_match(df_gattr$wkt_geometry, "^POINT")

  # Fractional integer nodata, out-of-range Float32 nodata, U64 2^64 boundary, and fractional SparseFile size rejected
  expect_error(tr_rast(matrix(c(NA_real_, 1), 1, 2), data_type = "uint8", nodata = 1e-10), "integral")
  expect_error(tr_rast(matrix(c(NA_real_, 1), 1, 2), data_type = "float32", nodata = 1e40), "Float32")
  expect_error(tr_rast(matrix(c(2^64, 1), 1, 2), data_type = "uint64"), "outside the representable range")
  expect_error(
    tr_rast("https://example.invalid/bad.tif", file_size = 1024.5, fetch_fn = function(o, l) raw(l)),
    "integral byte count"
  )

  # GeoParquet 1.1: 6-element XYZ bbox and rejection of measured (M) geometries
  v_xyz <- tr_vect(c("POINT Z (1 2 10)", "POINT Z (4 6 30)"), crs = "EPSG:4326")
  gp_xyz <- jsonlite::fromJSON(terrio:::tr_geoparquet_meta_build_impl(terrio:::.vect_handle(v_xyz), "geometry", ""), simplifyVector = TRUE)
  expect_equal(gp_xyz$columns$geometry$bbox, c(1, 2, 10, 4, 6, 30))

  v_m <- tr_vect("POINT M (1 2 7)", crs = "EPSG:4326")
  expect_error(terrio:::tr_geoparquet_meta_build_impl(terrio:::.vect_handle(v_m), "geometry", ""), "measured")

  # Arrow duplicate attribute column rejection & microsecond timestamp precision
  if (requireNamespace("nanoarrow", quietly = TRUE)) {
    dup_sc <- nanoarrow::na_struct(list(a = nanoarrow::na_int32(), a = nanoarrow::na_int32()))
    dup_arr <- nanoarrow::nanoarrow_array_init(dup_sc)
    dup_arr <- nanoarrow::nanoarrow_array_modify(
      dup_arr,
      list(
        length = 1L,
        null_count = 0L,
        buffers = list(NULL),
        children = list(nanoarrow::as_nanoarrow_array(1L), nanoarrow::as_nanoarrow_array(2L))
      )
    )
    expect_error(tr_from_arrow(nanoarrow::basic_array_stream(list(dup_arr), validate = FALSE)), "Duplicate attribute column")

    ts_sc <- nanoarrow::na_struct(list(t = nanoarrow::na_timestamp("us", timezone = "UTC")))
    ts_child <- nanoarrow::as_nanoarrow_array(c(1, 2), schema = nanoarrow::na_int64())
    nanoarrow::nanoarrow_array_set_schema(ts_child, nanoarrow::na_timestamp("us", timezone = "UTC"), validate = FALSE)
    ts_batch <- nanoarrow::nanoarrow_array_init(ts_sc)
    ts_batch <- nanoarrow::nanoarrow_array_modify(
      ts_batch,
      list(length = 2L, null_count = 0L, buffers = list(NULL), children = list(t = ts_child))
    )
    nanoarrow::nanoarrow_array_set_schema(ts_batch, ts_sc, validate = FALSE)
    v_ts <- tr_from_arrow(nanoarrow::basic_array_stream(list(ts_batch), validate = FALSE))
    expect_identical(as.data.frame(v_ts)$t, c("1970-01-01T00:00:00.000001Z", "1970-01-01T00:00:00.000002Z"))
  }
})
