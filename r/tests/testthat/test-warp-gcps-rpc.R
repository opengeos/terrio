# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

test_that("tr_warp() distinguishes homography, TPS, and polynomial orders 1..3 on non-affine GCPs", {
  # 1. Projective keystone trapezoid (width 8 at top line = 0, width 16 at bottom line = 8):
  #    homography hits exact corners [96, 112] x [200, 210], whereas 1st-order polynomial fits
  #    least-squares width 12 ([98, 110] x [200, 210]). Also verifies `auto` with 4 GCPs keeps
  #    GDAL's homography even when `order = 1L`, and `options(OutDec = ",")` works with `gcps`.
  m8 <- outer(seq_len(8), seq_len(8), function(r, c) as.double(10L * r + c))
  r8 <- tr_raster(m8, datatype = "float64")
  trap_df <- data.frame(
    pixel = c(0, 8, 0, 8),
    line = c(0, 0, 8, 8),
    x = c(100, 108, 96, 112),
    y = c(210, 210, 200, 200),
    id = c("ul", "ur", "ll", "lr"),
    info = c("c1", "c2", "c3", "c4")
  )
  trap_mat4 <- unname(as.matrix(trap_df[, c("pixel", "line", "x", "y")]))
  w_hom_bounds <- tr_warp(r8, src_crs = "EPSG:32610", res = 1, gcps = trap_mat4, gcp_method = "homography")
  w_poly1_bounds <- tr_warp(r8, src_crs = "EPSG:32610", res = 1, gcps = trap_df, order = 1L, gcp_method = "polynomial")
  expect_identical(tr_crs(w_hom_bounds)$epsg, 32610L)
  expect_equal(as.numeric(tr_bounds(w_hom_bounds)), c(96, 200, 112, 210), tolerance = 1e-6)
  expect_equal(as.numeric(tr_bounds(w_poly1_bounds)), c(98, 200, 110, 210), tolerance = 1e-6)

  grid_ext <- c(xmin = 100, ymin = 200, xmax = 108, ymax = 210)
  grid_sz <- c(width = 8L, height = 8L)
  w_hom <- tr_warp(
    r8, src_crs = "EPSG:32610", ext = grid_ext, size = grid_sz,
    resampling = "bilinear", error_threshold = 0, gcps = trap_mat4, gcp_method = "homography"
  )
  w_auto_ord1 <- tr_warp(
    r8, src_crs = "EPSG:32610", ext = grid_ext, size = grid_sz,
    resampling = "bilinear", error_threshold = 0, gcps = trap_df, order = 1L, gcp_method = "auto"
  )
  w_poly1 <- tr_warp(
    r8, src_crs = "EPSG:32610", ext = grid_ext, size = grid_sz,
    resampling = "bilinear", error_threshold = 0, gcps = trap_df, order = 1L, gcp_method = "polynomial"
  )
  expect_equal(tr_read(w_auto_ord1), tr_read(w_hom), tolerance = 1e-12)
  expect_gt(max(abs(tr_read(w_hom) - tr_read(w_poly1))), 1.0)

  old_dec <- options(OutDec = ",")
  on.exit(options(old_dec), add = TRUE)
  w_hom_comma <- tr_warp(
    r8, src_crs = "EPSG:32610", ext = grid_ext, size = grid_sz,
    resampling = "bilinear", error_threshold = 0, gcps = trap_df, gcp_method = "homography"
  )
  options(old_dec)
  expect_equal(tr_read(w_hom_comma), tr_read(w_hom), tolerance = 1e-12)

  # 2. Thin-plate spline (TPS) with localized interior deflection vs 1st-order polynomial:
  #    4 corners map [0, 8]^2 -> [100, 108] x [200, 208], plus center (4, 4) shifted +2.5 East to (106.5, 204).
  #    Source encodes pixel column center `col - 0.5`, so at (106.5, 204) exact TPS inverse returns 4.0,
  #    while reverse-OLS 1st-order polynomial `p(x) = 4 + (64 / 69) * (x - 104.5)` returns `4 + 128 / 69`.
  m_col <- matrix(rep(seq(0.5, 7.5, by = 1), each = 8L), 8L, 8L)
  r_col <- tr_raster(m_col, datatype = "float64")
  tps_mat5 <- cbind(
    c(0, 8, 0, 8, 4),
    c(0, 0, 8, 8, 4),
    c(100, 108, 100, 108, 106.5),
    c(208, 208, 200, 200, 204),
    0
  )
  tps_probe_ext <- c(xmin = 106, ymin = 203.5, xmax = 107, ymax = 204.5)
  w_tps <- tr_warp(
    r_col, src_crs = "EPSG:32610", ext = tps_probe_ext, size = c(width = 1L, height = 1L),
    resampling = "bilinear", error_threshold = 0, gcps = tps_mat5, gcp_method = "tps"
  )
  w_tps_poly1 <- tr_warp(
    r_col, src_crs = "EPSG:32610", ext = tps_probe_ext, size = c(width = 1L, height = 1L),
    resampling = "bilinear", error_threshold = 0, gcps = tps_mat5, order = 1L, gcp_method = "polynomial"
  )
  expect_equal(as.numeric(tr_read(w_tps)), 4.0, tolerance = 1e-6)
  expect_equal(as.numeric(tr_read(w_tps_poly1)), 4 + 128 / 69, tolerance = 1e-6)

  # 3. Quadratic (order = 2L) polynomial automorphism:
  #    x = 100 + p, y = 216 - l + 0.125 * p * (16 - p) has exact degree-2 inverse
  #    p = x - 100, l = 216 - y + 0.125 * (x - 100) * (16 - (x - 100)).
  m_line <- matrix(rep(seq(0.5, 15.5, by = 1), times = 16L), 16L, 16L)
  r_line <- tr_raster(m_line, datatype = "float64")
  pts <- expand.grid(pixel = c(0, 4, 8, 12, 16), line = c(0, 4, 8, 12, 16))
  pts2 <- transform(pts, x = 100 + pixel, y = 216 - line + 0.125 * pixel * (16 - pixel))

  w_q2_bounds <- tr_warp(r_line, src_crs = "EPSG:32610", gcps = pts2, order = 2L, gcp_method = "polynomial")
  w_q1_bounds <- tr_warp(r_line, src_crs = "EPSG:32610", gcps = pts2, order = 1L, gcp_method = "polynomial")
  expect_equal(as.numeric(tr_bounds(w_q2_bounds)), c(100, 200, 116, 224), tolerance = 1e-6)
  expect_equal(as.numeric(tr_bounds(w_q1_bounds)), c(100, 204, 116, 220), tolerance = 1e-6)

  # Probe at (x = 108.5, y = 212.5) -> p = 8.5, exact l = 3.5 + 0.125 * 8.5 * 7.5 = 11.46875 (vs ~7.5 for order 1)
  q2_probe <- c(xmin = 108, ymin = 212, xmax = 109, ymax = 213)
  w_q2_val <- tr_warp(
    r_line, src_crs = "EPSG:32610", ext = q2_probe, size = c(width = 1L, height = 1L),
    resampling = "bilinear", error_threshold = 0, gcps = pts2, order = 2L, gcp_method = "polynomial"
  )
  w_q1_val <- tr_warp(
    r_line, src_crs = "EPSG:32610", ext = q2_probe, size = c(width = 1L, height = 1L),
    resampling = "bilinear", error_threshold = 0, gcps = pts2, order = 1L, gcp_method = "polynomial"
  )
  expect_equal(as.numeric(tr_read(w_q2_val)), 11.46875, tolerance = 1e-6)
  expect_gt(abs(as.numeric(tr_read(w_q2_val)) - as.numeric(tr_read(w_q1_val))), 3.0)

  # 4. Cubic (order = 3L) odd polynomial automorphism:
  #    x = 100 + p, y = 216 - l + (p - 8)^3 / 128 has exact degree-3 inverse
  #    l = 216 - y + (x - 108)^3 / 128, while its symmetry gives zero quadratic term under order = 2L.
  pts3 <- transform(pts, x = 100 + pixel, y = 216 - line + ((pixel - 8)^3) / 128)
  # Probe at (x = 102.5, y = 208.5) -> p = 2.5, exact l = 7.5 + (-5.5)^3 / 128 = 6.2001953125
  q3_probe <- c(xmin = 102, ymin = 208, xmax = 103, ymax = 209)
  w_c3_val <- tr_warp(
    r_line, src_crs = "EPSG:32610", ext = q3_probe, size = c(width = 1L, height = 1L),
    resampling = "bilinear", error_threshold = 0, gcps = pts3, order = 3L, gcp_method = "polynomial"
  )
  w_c2_val <- tr_warp(
    r_line, src_crs = "EPSG:32610", ext = q3_probe, size = c(width = 1L, height = 1L),
    resampling = "bilinear", error_threshold = 0, gcps = pts3, order = 2L, gcp_method = "polynomial"
  )
  expect_equal(as.numeric(tr_read(w_c3_val)), 6.2001953125, tolerance = 1e-6)
  expect_gt(abs(as.numeric(tr_read(w_c3_val)) - as.numeric(tr_read(w_c2_val))), 0.9)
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

  # Height-dependent RPC + RPC_HEIGHT shifts output extent
  rpc_h <- rpc_list
  rpc_h$SAMP_NUM_COEFF <- c(0, 1, 0, 0.5, rep(0, 16))
  rw_h0 <- tr_warp(r, rpc = rpc_h, res = 0.01)
  rw_h500 <- tr_warp(r, rpc = rpc_h, res = 0.01, transformer_options = c(RPC_HEIGHT = "500"))
  expect_false(isTRUE(all.equal(as.numeric(tr_bounds(rw_h0)), as.numeric(tr_bounds(rw_h500)))))

  # Malformed or incomplete explicit RPC metadata lists are rejected
  rpc_missing <- rpc_list
  rpc_missing$LINE_OFF <- NULL
  expect_error(tr_warp(r, rpc = rpc_missing, res = 0.01), "LINE_OFF")

  rpc_typo <- rpc_missing
  rpc_typo$LINE_OFFS <- 5
  expect_error(tr_warp(r, rpc = rpc_typo, res = 0.01), "LINE_OFFS")

  rpc_short <- rpc_list
  rpc_short$LINE_NUM_COEFF <- line_num[1:19]
  expect_error(tr_warp(r, rpc = rpc_short, res = 0.01), "20 coefficients")

  rpc_zero_scale <- rpc_list
  rpc_zero_scale$LINE_SCALE <- 0
  expect_error(tr_warp(r, rpc = rpc_zero_scale, res = 0.01), "non-zero")

  rpc_empty_num <- rpc_list
  rpc_empty_num$LINE_OFF <- numeric(0)
  expect_error(tr_warp(r, rpc = rpc_empty_num, res = 0.01), "empty")
})

test_that("tr_warp() expands ~ in dst and RPC_DEM", {
  skip_on_os("windows")
  m <- matrix(as.double(seq_len(100)), 10, 10, byrow = TRUE)
  r <- tr_raster(m, datatype = "float64")
  rpc_h <- list(
    LINE_OFF = 5, SAMP_OFF = 5, LAT_OFF = 45, LONG_OFF = 10, HEIGHT_OFF = 0,
    LINE_SCALE = 5, SAMP_SCALE = 5, LAT_SCALE = 0.05, LONG_SCALE = 0.05, HEIGHT_SCALE = 500,
    LINE_NUM_COEFF = c(0, 0, -1, rep(0, 17)),
    LINE_DEN_COEFF = c(1, rep(0, 19)),
    SAMP_NUM_COEFF = c(0, 1, 0, 0.5, rep(0, 16)),
    SAMP_DEN_COEFF = c(1, rep(0, 19))
  )

  tmp_home <- tempfile("tr_home_")
  dir.create(tmp_home)
  old_home <- Sys.getenv("HOME", unset = NA_character_)
  on.exit({
    if (is.na(old_home)) Sys.unsetenv("HOME") else Sys.setenv(HOME = old_home)
    unlink(tmp_home, recursive = TRUE)
  }, add = TRUE)
  Sys.setenv(HOME = tmp_home)
  if (!identical(path.expand("~"), tmp_home)) {
    skip("path.expand('~') cached initial HOME on this platform")
  }
  dem_path <- file.path(tmp_home, "dem.tif")
  tr_write(
    tr_raster(matrix(500, 8, 8), ext = c(xmin = 9.5, ymin = 44.5, xmax = 10.5, ymax = 45.5), crs = "EPSG:4326"),
    dem_path
  )
  rw_h500 <- tr_warp(r, res = 0.01, transformer_options = c(RPC_HEIGHT = "500"), rpc = rpc_h)
  rw_dem <- tr_warp(
    r,
    res = 0.01,
    transformer_options = c(RPC_DEM = "~/dem.tif"),
    dst = "~/warped_rpc.tif",
    rpc = rpc_h
  )
  expect_true(file.exists(file.path(tmp_home, "warped_rpc.tif")))
  expect_equal(as.numeric(tr_bounds(rw_dem)), as.numeric(tr_bounds(rw_h500)), tolerance = 1e-4)
  expect_equal(tr_read(rw_dem), tr_read(rw_h500), tolerance = 1e-6)
})

test_that("tr_warp() reads VRT GCPs, VRT RPC domains, and sidecars, and rejects stale native sources", {
  raw_tif <- tempfile(fileext = ".tif")
  vrt_in <- tempfile(fileext = ".vrt")
  vrt_nocrs <- tempfile(fileext = ".vrt")
  rpc_vrt <- tempfile(fileext = ".vrt")
  out_tif <- tempfile(fileext = ".tif")
  out_vrt <- tempfile(fileext = ".vrt")
  rpc_base <- tempfile(fileext = ".tif")
  rpc_repl <- tempfile(fileext = ".tif")
  rpc_txt <- paste0(tools::file_path_sans_ext(rpc_base), "_RPC.TXT")
  on.exit(unlink(c(raw_tif, vrt_in, vrt_nocrs, rpc_vrt, out_tif, out_vrt, rpc_base, rpc_repl, rpc_txt)), add = TRUE)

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
  expect_equal(as.numeric(tr_bounds(w_eager)), as.numeric(tr_bounds(w_mem)), tolerance = 1e-9)
  expect_equal(as.numeric(tr_bounds(w_tif)), as.numeric(tr_bounds(w_mem)), tolerance = 1e-9)
  expect_equal(as.numeric(tr_bounds(w_vrt)), as.numeric(tr_bounds(w_mem)), tolerance = 1e-9)
  expect_equal(tr_read(w_eager), tr_read(w_mem), tolerance = 1e-12)
  expect_equal(tr_read(w_tif), tr_read(w_mem), tolerance = 1e-12)
  expect_equal(tr_read(w_vrt), tr_read(w_mem), tolerance = 1e-12)

  # Embedded GCPs without SRS + tr_assign_crs() + names<- override match tr_warp(r_vrt, "EPSG:4326", order = 1L)
  writeLines(sub("  <SRS>EPSG:32610</SRS>\n", "", sub(' Projection="EPSG:32610"', "", vrt_xml)), vrt_nocrs)
  r_assigned <- tr_assign_crs(tr_raster(vrt_nocrs), "EPSG:32610")
  names(r_assigned) <- "elev"
  w_assigned <- tr_warp(r_assigned, "EPSG:4326", order = 1L)
  w_ref_4326 <- tr_warp(r_vrt, "EPSG:4326", order = 1L)
  expect_identical(tr_crs(w_assigned)$epsg, 4326L)
  expect_identical(names(w_assigned), "elev")
  expect_equal(as.numeric(tr_bounds(w_assigned)), as.numeric(tr_bounds(w_ref_4326)), tolerance = 1e-9)
  expect_equal(as.numeric(tr_read(w_assigned)), as.numeric(tr_read(w_ref_4326)), tolerance = 1e-12)

  # VRT carrying <Metadata domain="RPC"> and no geotransform agrees between automatic warp and rpc = TRUE
  coeff_str <- function(idx_one, val = "1") {
    v <- rep("0", 20L)
    v[idx_one] <- val
    paste(v, collapse = " ")
  }
  rpc_vrt_xml <- paste0(
    '<VRTDataset rasterXSize="4" rasterYSize="4">\n',
    '  <Metadata domain="RPC">\n',
    '    <MDI key="LINE_OFF">2</MDI>\n',
    '    <MDI key="SAMP_OFF">2</MDI>\n',
    '    <MDI key="LAT_OFF">45</MDI>\n',
    '    <MDI key="LONG_OFF">10</MDI>\n',
    '    <MDI key="HEIGHT_OFF">0</MDI>\n',
    '    <MDI key="LINE_SCALE">2</MDI>\n',
    '    <MDI key="SAMP_SCALE">2</MDI>\n',
    '    <MDI key="LAT_SCALE">0.02</MDI>\n',
    '    <MDI key="LONG_SCALE">0.02</MDI>\n',
    '    <MDI key="HEIGHT_SCALE">500</MDI>\n',
    '    <MDI key="LINE_NUM_COEFF">', coeff_str(3L, "-1"), '</MDI>\n',
    '    <MDI key="LINE_DEN_COEFF">', coeff_str(1L, "1"), '</MDI>\n',
    '    <MDI key="SAMP_NUM_COEFF">', coeff_str(2L, "1"), '</MDI>\n',
    '    <MDI key="SAMP_DEN_COEFF">', coeff_str(1L, "1"), '</MDI>\n',
    '  </Metadata>\n',
    '  <VRTRasterBand dataType="Float64" band="1">\n',
    '    <SimpleSource>\n',
    '      <SourceFilename relativeToVRT="0">', raw_tif, '</SourceFilename>\n',
    '      <SourceBand>1</SourceBand>\n',
    '    </SimpleSource>\n',
    '  </VRTRasterBand>\n',
    '</VRTDataset>'
  )
  writeLines(rpc_vrt_xml, rpc_vrt)
  w_vrt_rpc_auto <- tr_warp(tr_raster(rpc_vrt), res = 0.01)
  w_vrt_rpc_forced <- tr_warp(tr_raster(rpc_vrt), res = 0.01, rpc = TRUE)
  expect_identical(tr_crs(w_vrt_rpc_auto)$epsg, 4326L)
  expect_equal(as.numeric(tr_bounds(w_vrt_rpc_auto)), c(9.975, 44.985, 10.015, 45.025), tolerance = 1e-6)
  expect_equal(as.numeric(tr_bounds(w_vrt_rpc_auto)), as.numeric(tr_bounds(w_vrt_rpc_forced)), tolerance = 1e-9)
  expect_equal(tr_read(w_vrt_rpc_auto), tr_read(w_vrt_rpc_forced), tolerance = 1e-12)

  # _RPC.TXT sidecar on a georeferenced GeoTIFF forced via rpc = TRUE (lazy & eager)
  tr_write(tr_raster(m, ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:32610"), rpc_base)
  r_before_sidecar <- tr_raster(rpc_base)
  r_assigned_before <- tr_assign_crs(r_before_sidecar, "EPSG:32610")
  orig_mtime <- file.info(rpc_base)$mtime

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

  w_rpc <- tr_warp(tr_raster(rpc_base), res = 0.01, rpc = TRUE)
  w_rpc_eager <- tr_warp(tr_raster(rpc_base, lazy = FALSE), res = 0.01, rpc = TRUE)
  expect_identical(tr_crs(w_rpc)$epsg, 4326L)
  expect_equal(as.numeric(tr_bounds(w_rpc)), c(9.975, 44.985, 10.015, 45.025), tolerance = 1e-6)
  expect_equal(as.numeric(tr_bounds(w_rpc_eager)), as.numeric(tr_bounds(w_rpc)), tolerance = 1e-9)
  expect_equal(tr_read(w_rpc_eager), tr_read(w_rpc), tolerance = 1e-12)
  expect_error(tr_warp(tr_raster(raw_tif), rpc = TRUE), "no RPC metadata")

  # Atomic equal-size replacement with restored mtime invalidates native SourcePath (inode/ctime)
  # across both lazy and overridden handles, preventing sidecar reads from the replacement file.
  if (.Platform$OS.type == "unix") {
    writeBin(readBin(rpc_base, "raw", n = file.info(rpc_base)$size), rpc_repl)
    Sys.setFileTime(rpc_repl, orig_mtime)
    expect_true(file.rename(rpc_repl, rpc_base))
    expect_identical(terrio:::.env_field(r_before_sidecar, "file_stamp"), terrio:::.file_stamp(rpc_base))
    expect_error(tr_warp(r_before_sidecar, rpc = TRUE), "no RPC metadata")
    expect_error(tr_warp(r_assigned_before, rpc = TRUE), "no RPC metadata")
  }
})

test_that("tr_warp() validates conflicting or invalid gcps, rpc, and VRT dst arguments", {
  r <- tr_raster(matrix(1:9, 3, 3), ext = c(xmin = 0, ymin = 0, xmax = 3, ymax = 3), crs = "EPSG:4326")
  g <- matrix(c(0, 0, 0, 3, 3, 0, 3, 3, 0, 3, 0, 0, 3, 3, 3, 0), ncol = 4, byrow = TRUE)
  expect_error(tr_warp(r, gcps = g, rpc = TRUE), "either `gcps` or `rpc`")
  expect_error(tr_warp(r, rpc = TRUE, gcp_method = "tps"), "cannot be combined")
  expect_error(tr_warp(r, rpc = TRUE, order = 2L), "cannot be combined")
  expect_error(tr_warp(r, gcps = g, order = 2L, gcp_method = "tps"), "order")
  expect_error(tr_warp(r, gcps = g, order = 1L, gcp_method = "homography"), "order")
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
