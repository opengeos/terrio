# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

test_that("tr_warp() supports explicit GCPs across polynomial orders, homography, and TPS", {
  m <- matrix(as.double(seq_len(16)), 4, 4, byrow = TRUE)
  r <- tr_raster(m, datatype = "float64")

  # 4-corner affine mapping from pixel (0..4, 0..4) to map (100..108, 200..208)
  gcps_df <- data.frame(
    pixel = c(0, 4, 0, 4),
    line = c(0, 0, 4, 4),
    x = c(100, 108, 100, 108),
    y = c(208, 208, 200, 200),
    id = c("ul", "ur", "ll", "lr"),
    info = c("c1", "c2", "c3", "c4")
  )

  w_poly1 <- tr_warp(r, src_crs = "EPSG:32610", gcps = gcps_df, order = 1L, gcp_method = "polynomial")
  expect_identical(tr_crs(w_poly1)$epsg, 32610L)
  expect_equal(as.numeric(tr_bounds(w_poly1)), c(100, 200, 108, 208), tolerance = 1e-9)
  expect_identical(dim(w_poly1), c(4L, 4L, 1L))
  expect_equal(as.matrix(w_poly1), m, tolerance = 1e-12)

  # Unnamed 4-col and 5-col numeric matrices + auto/homography (4 GCPs) & tps
  gcps_mat4 <- unname(as.matrix(gcps_df[, c("pixel", "line", "x", "y")]))
  gcps_mat5 <- cbind(gcps_mat4, 0)
  w_hom <- tr_warp(r, src_crs = "EPSG:32610", gcps = gcps_mat4, gcp_method = "auto")
  expect_equal(as.matrix(w_hom), m, tolerance = 1e-9)
  w_tps <- tr_warp(r, src_crs = "EPSG:32610", gcps = gcps_mat5, gcp_method = "tps")
  expect_equal(as.matrix(w_tps), m, tolerance = 1e-9)

  # Order 2 (6+ non-collinear GCPs) and order 3 (10+ non-collinear GCPs)
  pts2 <- expand.grid(pixel = c(0, 2, 4), line = c(0, 2, 4))
  pts2$x <- 100 + 2 * pts2$pixel
  pts2$y <- 208 - 2 * pts2$line
  expect_equal(as.matrix(tr_warp(r, src_crs = "EPSG:32610", gcps = pts2, order = 2L)), m, tolerance = 1e-9)

  pts3 <- expand.grid(pixel = c(0, 1, 3, 4), line = c(0, 1, 3, 4))
  pts3$x <- 100 + 2 * pts3$pixel
  pts3$y <- 208 - 2 * pts3$line
  expect_equal(as.matrix(tr_warp(r, src_crs = "EPSG:32610", gcps = pts3, order = 3L)), m, tolerance = 1e-9)
})

test_that("tr_warp() supports explicit RPC metadata, OutDec = ',' locales, and transformer_options", {
  m <- matrix(as.double(seq_len(100)), 10, 10, byrow = TRUE)
  r <- tr_raster(m, datatype = "float64")

  # Affine RPC mapping: SAMP_NUM = [0, 1, 0, ...], LINE_NUM = [0, 0, -1, ...]
  samp_num <- c(0, 1, rep(0, 18))
  line_num <- c(0, 0, -1, rep(0, 17))
  denom <- c(1, rep(0, 19))
  rpc_list <- list(
    LINE_OFF = 5, SAMP_OFF = 5, LAT_OFF = 45, LONG_OFF = 10, HEIGHT_OFF = 0,
    LINE_SCALE = 5, SAMP_SCALE = 5, LAT_SCALE = 0.05, LONG_SCALE = 0.05, HEIGHT_SCALE = 500,
    LINE_NUM_COEFF = line_num, LINE_DEN_COEFF = denom,
    SAMP_NUM_COEFF = samp_num, SAMP_DEN_COEFF = denom
  )

  rw <- tr_warp(r, rpc = rpc_list, res = 0.01)
  expect_identical(tr_crs(rw)$epsg, 4326L)
  expect_equal(as.numeric(tr_bounds(rw)), c(9.945, 44.955, 10.045, 45.055), tolerance = 1e-6)

  # Locale invariance when options(OutDec = ",") is active
  old_dec <- options(OutDec = ",")
  on.exit(options(old_dec), add = TRUE)
  rw_comma <- tr_warp(r, rpc = rpc_list, res = 0.01)
  options(old_dec)
  expect_equal(tr_read(rw_comma), tr_read(rw), tolerance = 1e-12)

  # Height-dependent RPC + RPC_HEIGHT transformer option shifts output extent
  rpc_h <- rpc_list
  rpc_h$SAMP_NUM_COEFF <- c(0, 1, 0, 0.5, rep(0, 16))
  rw_h0 <- tr_warp(r, rpc = rpc_h, res = 0.01)
  rw_h500 <- tr_warp(r, rpc = rpc_h, res = 0.01, transformer_options = c(RPC_HEIGHT = "500"))
  expect_false(isTRUE(all.equal(as.numeric(tr_bounds(rw_h0)), as.numeric(tr_bounds(rw_h500)))))
})

test_that("tr_warp() reads embedded VRT GCPs and _RPC.TXT sidecars across lazy, eager, and overridden handles", {
  raw_tif <- tempfile(fileext = ".tif")
  vrt_in <- tempfile(fileext = ".vrt")
  vrt_nocrs <- tempfile(fileext = ".vrt")
  out_tif <- tempfile(fileext = ".tif")
  out_vrt <- tempfile(fileext = ".vrt")
  rpc_base <- tempfile(fileext = ".tif")
  rpc_txt <- paste0(tools::file_path_sans_ext(rpc_base), "_RPC.TXT")
  on.exit(unlink(c(raw_tif, vrt_in, vrt_nocrs, out_tif, out_vrt, rpc_base, rpc_txt)), add = TRUE)

  m <- matrix(as.double(1:16), 4, 4, byrow = TRUE)
  tr_write(tr_raster(m), raw_tif, creation_options = c(GEOREFERENCED = "NO"))
  vrt_xml <- paste0(
    '<VRTDataset rasterXSize="4" rasterYSize="4">\n',
    '  <SRS>EPSG:32610</SRS>\n',
    '  <GCPList Projection="EPSG:32610">\n',
    '    <GCP Id="1" Pixel="0" Line="0" X="100" Y="204" />\n',
    '    <GCP Id="2" Pixel="4" Line="0" X="104" Y="204" />\n',
    '    <GCP Id="3" Pixel="0" Line="4" X="100" Y="200" />\n',
    '    <GCP Id="4" Pixel="4" Line="4" X="104" Y="200" />\n',
    '  </GCPList>\n',
    '  <VRTRasterBand dataType="Float64" band="1">\n',
    '    <SimpleSource>\n',
    '      <SourceFilename relativeToVRT="0">', raw_tif, '</SourceFilename>\n',
    '      <SourceBand>1</SourceBand>\n',
    '    </SimpleSource>\n',
    '  </VRTRasterBand>\n',
    '</VRTDataset>'
  )
  writeLines(vrt_xml, vrt_in)

  r_vrt <- tr_raster(vrt_in)
  w_auto <- tr_warp(r_vrt)
  w_mem <- tr_warp(r_vrt, order = 1L)
  w_eager <- tr_warp(tr_raster(vrt_in, lazy = FALSE), order = 1L)
  w_tif <- tr_warp(r_vrt, dst = out_tif, order = 1L)
  w_vrt <- tr_warp(r_vrt, dst = out_vrt, order = 1L)
  expect_equal(as.numeric(tr_bounds(w_auto)), c(100, 200, 104, 204), tolerance = 1e-9)
  expect_equal(tr_read(w_eager), tr_read(w_mem), tolerance = 1e-12)
  expect_equal(tr_read(w_tif), tr_read(w_mem), tolerance = 1e-12)
  expect_equal(tr_read(w_vrt), tr_read(w_mem), tolerance = 1e-12)

  # Embedded GCPs without SRS + tr_assign_crs() + names<- override preserved through warp_lazy
  writeLines(sub("  <SRS>EPSG:32610</SRS>\n", "", sub(' Projection="EPSG:32610"', "", vrt_xml)), vrt_nocrs)
  r_assigned <- tr_assign_crs(tr_raster(vrt_nocrs), "EPSG:32610")
  names(r_assigned) <- "elev"
  w_assigned <- tr_warp(r_assigned, "EPSG:4326", order = 1L)
  expect_identical(tr_crs(w_assigned)$epsg, 4326L)
  expect_identical(names(w_assigned), "elev")

  # Unreferenced GeoTIFF with explicit GCPs
  raw_gcp_df <- data.frame(pixel = c(0, 4, 0, 4), line = c(0, 0, 4, 4), x = c(100, 104, 100, 104), y = c(204, 204, 200, 200))
  w_raw_mem <- tr_warp(tr_raster(raw_tif), src_crs = "EPSG:32610", gcps = raw_gcp_df, order = 1L)
  expect_equal(as.numeric(tr_bounds(w_raw_mem)), c(100, 200, 104, 204), tolerance = 1e-9)

  # _RPC.TXT sidecar on a georeferenced GeoTIFF forced via rpc = TRUE (lazy & eager)
  tr_write(tr_raster(m, ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:32610"), rpc_base)
  writeLines(c(
    "ERR_BIAS: -1",
    "ERR_RAND: -1",
    "LINE_OFF: 2",
    "SAMP_OFF: 2",
    "LAT_OFF: 45",
    "LONG_OFF: 10",
    "HEIGHT_OFF: 0",
    "LINE_SCALE: 2",
    "SAMP_SCALE: 2",
    "LAT_SCALE: 0.02",
    "LONG_SCALE: 0.02",
    "HEIGHT_SCALE: 500",
    "LINE_NUM_COEFF_1: 0", "LINE_NUM_COEFF_2: 0", "LINE_NUM_COEFF_3: -1",
    paste0("LINE_NUM_COEFF_", 4:20, ": 0"),
    "LINE_DEN_COEFF_1: 1",
    paste0("LINE_DEN_COEFF_", 2:20, ": 0"),
    "SAMP_NUM_COEFF_1: 0", "SAMP_NUM_COEFF_2: 1",
    paste0("SAMP_NUM_COEFF_", 3:20, ": 0"),
    "SAMP_DEN_COEFF_1: 1",
    paste0("SAMP_DEN_COEFF_", 2:20, ": 0")
  ), rpc_txt)

  w_rpc <- tr_warp(tr_raster(rpc_base), rpc = TRUE, res = 0.01)
  w_rpc_eager <- tr_warp(tr_raster(rpc_base, lazy = FALSE), rpc = TRUE, res = 0.01)
  expect_identical(tr_crs(w_rpc)$epsg, 4326L)
  expect_equal(as.numeric(tr_bounds(w_rpc)), c(9.975, 44.985, 10.015, 45.025), tolerance = 1e-6)
  expect_equal(tr_read(w_rpc_eager), tr_read(w_rpc), tolerance = 1e-12)
  expect_error(tr_warp(tr_raster(raw_tif), rpc = TRUE), "no RPC metadata")
})

test_that("tr_warp() validates conflicting or invalid gcps, rpc, and VRT dst arguments", {
  r <- tr_raster(matrix(1:9, 3, 3), ext = c(xmin = 0, ymin = 0, xmax = 3, ymax = 3), crs = "EPSG:4326")
  g <- matrix(c(0, 0, 0, 3, 3, 0, 3, 3, 0, 3, 0, 0), ncol = 4, byrow = TRUE)
  expect_error(tr_warp(r, gcps = g, rpc = TRUE), "either `gcps` or `rpc`")
  expect_error(tr_warp(r, rpc = TRUE, gcp_method = "tps"), "cannot be combined")
  expect_error(tr_warp(r, rpc = TRUE, order = 2L), "cannot be combined")
  expect_error(tr_warp(r, "EPSG:3857", gcp_method = "tps"), "no GCPs")
  expect_error(tr_warp(r, "EPSG:3857", order = 2L), "no GCPs")
  expect_error(tr_warp(r, "EPSG:3857", dst = "https://example.com/out.vrt"), "local")
  expect_error(tr_warp(r, gcps = g, order = 4L), "0..3")
  expect_error(tr_warp(r, gcps = g[0, , drop = FALSE]), "at least one")
  expect_error(tr_warp(r, gcps = data.frame(pixel = 0, line = 0, x = 0)), "columns named")
  g_na <- g
  g_na[1, 1] <- NA_real_
  expect_error(tr_warp(r, gcps = g_na), "finite")
})
