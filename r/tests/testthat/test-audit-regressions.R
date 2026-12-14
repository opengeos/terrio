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
