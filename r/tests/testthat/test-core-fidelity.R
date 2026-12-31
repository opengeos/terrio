# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

test_that("tr_info() and print() match core dataset metadata and text", {
  skip_if_not_installed("jsonlite")
  tf <- tempfile(fileext = ".tif")
  on.exit(unlink(tf), add = TRUE)

  b1 <- matrix(as.double(1:6), 2, 3, byrow = TRUE)
  b2 <- matrix(as.double(11:16), 2, 3, byrow = TRUE)
  arr <- array(c(b1, b2), dim = c(2L, 3L, 2L))
  r <- tr_raster(
    arr,
    ext = c(xmin = 500000, ymin = 4099940, xmax = 500090, ymax = 4100000),
    crs = "EPSG:32613",
    nodata = -9999,
    names = c("red", "nir")
  )
  tr_write(r, tf)

  r_disk <- tr_raster(tf)
  inf <- tr_info(r_disk)
  expect_identical(inf$driver, "GTiff")
  expect_identical(inf$size, c(3L, 2L))
  expect_equal(inf$geo_transform, c(500000, 30, 0, 4100000, 0, -30), tolerance = 1e-12)
  expect_identical(inf$bands$description, c("red", "nir"))

  printed <- capture.output(print(r_disk))
  expect_identical(printed[1L], "<terrio_rast> lazy")
  expect_true(any(printed == "Driver: GTiff"))
  expect_true(any(printed == "Size: 3 x 2, 2 band(s)"))
  expect_true(any(grepl("^CRS: EPSG:32613", printed)))
})

test_that("print() matches terrio CLI info text when TERRIO_CLI is set", {
  cli <- Sys.getenv("TERRIO_CLI", unset = "")
  skip_if_not(nzchar(cli) && file.exists(cli), "TERRIO_CLI not set")
  tf <- tempfile(fileext = ".tif")
  on.exit(unlink(tf), add = TRUE)
  r <- tr_raster(
    matrix(as.double(1:6), 2, 3, byrow = TRUE),
    ext = c(xmin = 500000, ymin = 4099940, xmax = 500090, ymax = 4100000),
    crs = "EPSG:32613"
  )
  tr_write(r, tf)
  printed <- capture.output(print(tr_raster(tf)))
  cli_out <- system2(cli, c("info", shQuote(tf)), stdout = TRUE)
  expect_identical(printed[-1L], cli_out)
})

test_that("core operations match analytical terrio core results without system GDAL", {
  # 1. tr_transform_points: Web Mercator origin and round-trip
  pt <- tr_transform_points(c(x = 0, y = 0), "EPSG:4326", "EPSG:3857")
  expect_lte(max(abs(as.numeric(pt) - c(0, 0))), 1e-9)
  pt_back <- tr_transform_points(pt, "EPSG:3857", "EPSG:4326")
  expect_lte(max(abs(as.numeric(pt_back) - c(0, 0))), 1e-9)

  # 2. tr_clip: bbox outward snap & polygon cutline mask
  r <- tr_raster(
    matrix(seq_len(100), 10, 10, byrow = TRUE),
    ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10),
    crs = "EPSG:4326",
    nodata = -1
  )
  rc_bbox <- tr_clip(r, c(xmin = 2.2, ymin = 3.2, xmax = 5.8, ymax = 6.8))
  expect_identical(dim(rc_bbox), c(4L, 4L, 1L))
  expect_identical(as.numeric(tr_bounds(rc_bbox)), c(2, 3, 6, 7))

  poly <- tr_vector("POLYGON ((2 2, 6 2, 6 6, 2 6, 2 2))", crs = "EPSG:4326")
  rc_mask <- tr_clip(r, poly, mask = TRUE)
  expect_identical(dim(rc_mask), c(4L, 4L, 1L))
  expect_false(anyNA(tr_read(rc_mask)))

  # 3. tr_warp: nearest vs bilinear preserve CRS & grid bounds
  rw <- tr_warp(r, dst_crs = "EPSG:3857", resampling = "bilinear", size = c(width = 8L, height = 8L))
  expect_identical(dim(rw), c(8L, 8L, 1L))
  expect_identical(tr_crs(rw)$epsg, 3857L)

  # 4. tr_dem: tilted plane z = 3x + 4y (slope = 5 -> atan(5) rad; edges NA)
  gx <- matrix(rep(seq(0, 90, by = 10), each = 10), 10, 10)
  gy <- matrix(rep(seq(90, 0, by = -10), times = 10), 10, 10)
  plane <- tr_raster(3 * gx + 4 * gy, ext = c(xmin = 0, ymin = 0, xmax = 100, ymax = 100), crs = "EPSG:3857")
  slp <- tr_dem(plane, "slope")
  slp_vals <- tr_read(slp)[, , 1L]
  expect_true(all(is.na(slp_vals[1L, ])))
  expect_true(all(is.na(slp_vals[, 1L])))
  interior <- slp_vals[2:9, 2:9]
  expect_lte(max(abs(interior - (atan(5) * 180 / pi))), 1e-5)

  # 5. tr_zonal_stats: exact mean and population stddev on 2x2 interior
  z <- tr_vector("POLYGON ((2 2, 4 2, 4 4, 2 4, 2 2))", crs = "EPSG:4326")
  r4 <- tr_raster(
    matrix(c(1, 2, 3, 4,
             5, 6, 7, 8,
             9, 10, 11, 12,
             13, 14, 15, 16), 4, 4, byrow = TRUE),
    ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4),
    crs = "EPSG:4326"
  )
  zs <- as.data.frame(tr_zonal_stats(z, r4, stats = c("count", "min", "max", "mean", "stddev"), fractional = TRUE))
  # Covered cells: rows 1-2 (y in 2..4), cols 3-4 (x in 2..4) -> values 3, 4, 7, 8
  expect_lte(abs(zs$raster1_b1_count - 4), 1e-9)
  expect_lte(abs(zs$raster1_b1_min - 3), 1e-9)
  expect_lte(abs(zs$raster1_b1_max - 8), 1e-9)
  expect_lte(abs(zs$raster1_b1_mean - 5.5), 1e-9)
  expect_lte(abs(zs$raster1_b1_stddev - sqrt(mean((c(3, 4, 7, 8) - 5.5)^2))), 1e-9)
})

test_that("R operations match terrio CLI outputs when TERRIO_CLI is set", {
  cli <- Sys.getenv("TERRIO_CLI", unset = "")
  skip_if_not(nzchar(cli), "TERRIO_CLI not set")
  if (!file.exists(cli)) {
    stop(sprintf("TERRIO_CLI is set to '%s', but that file does not exist.", cli), call. = FALSE)
  }

  src_tif <- tempfile(fileext = ".tif")
  cli_warp_tif <- tempfile(fileext = ".tif")
  cli_dem_tif <- tempfile(fileext = ".tif")
  cli_clip_tif <- tempfile(fileext = ".tif")
  cli_contour_fgb <- tempfile(fileext = ".fgb")
  poly_fgb <- tempfile(fileext = ".fgb")
  cli_rast_tif <- tempfile(fileext = ".tif")
  zones_fgb <- tempfile(fileext = ".fgb")
  zonal_src_tif <- tempfile(fileext = ".tif")
  cli_zonal_fgb <- tempfile(fileext = ".fgb")
  on.exit(unlink(c(
    src_tif, cli_warp_tif, cli_dem_tif, cli_clip_tif, cli_contour_fgb,
    poly_fgb, cli_rast_tif, zones_fgb, zonal_src_tif, cli_zonal_fgb
  )), add = TRUE)

  r <- tr_raster(
    matrix(as.double(seq_len(100)), 10, 10, byrow = TRUE),
    ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10),
    crs = "EPSG:4326",
    nodata = -1
  )
  tr_write(r, src_tif)

  # 1. tr_warp vs terrio warp
  expect_identical(system2(cli, c("warp", shQuote(src_tif), shQuote(cli_warp_tif), "--t-srs", "EPSG:3857", "--resampling", "bilinear", "--ts", "8", "8")), 0L)
  rw_r <- tr_warp(r, dst_crs = "EPSG:3857", resampling = "bilinear", size = c(width = 8L, height = 8L))
  rw_cli <- tr_raster(cli_warp_tif)
  expect_equal(tr_read(rw_r), tr_read(rw_cli), tolerance = 1e-12)
  expect_equal(as.numeric(tr_bounds(rw_r)), as.numeric(tr_bounds(rw_cli)), tolerance = 1e-9)

  # 2. tr_dem vs terrio dem slope
  expect_identical(system2(cli, c("dem", "slope", shQuote(src_tif), shQuote(cli_dem_tif))), 0L)
  dem_r <- tr_dem(r, "slope")
  dem_cli <- tr_raster(cli_dem_tif)
  expect_equal(tr_read(dem_r), tr_read(dem_cli), tolerance = 1e-6)

  # 3. tr_clip vs terrio raster-clip --bbox
  expect_identical(system2(cli, c("raster-clip", shQuote(src_tif), shQuote(cli_clip_tif), "--bbox", "2.2,3.2,5.8,6.8")), 0L)
  clip_r <- tr_clip(r, c(xmin = 2.2, ymin = 3.2, xmax = 5.8, ymax = 6.8))
  clip_cli <- tr_raster(cli_clip_tif)
  expect_identical(tr_read(clip_r), tr_read(clip_cli))
  expect_identical(as.numeric(tr_bounds(clip_r)), as.numeric(tr_bounds(clip_cli)))

  # 4. tr_contour vs terrio contour
  expect_identical(system2(cli, c("contour", shQuote(src_tif), shQuote(cli_contour_fgb), "--interval", "25")), 0L)
  cnt_r <- tr_contour(r, interval = 25)
  cnt_cli <- tr_vector(cli_contour_fgb)
  expect_identical(dim(cnt_r), dim(cnt_cli))
  expect_equal(sort(as.data.frame(cnt_r)$ELEV), sort(as.data.frame(cnt_cli)$ELEV))

  # 5. tr_rasterize vs terrio rasterize
  poly <- tr_vector("POLYGON ((2 2, 6 2, 6 6, 2 6, 2 2))", crs = "EPSG:4326")
  tr_write(poly, poly_fgb)
  expect_identical(system2(cli, c("rasterize", shQuote(poly_fgb), shQuote(cli_rast_tif), "--burn", "1", "--tr", "1", "1", "--te", "0", "0", "10", "10")), 0L)
  rst_r <- tr_rasterize(poly, burn = 1, res = 1, ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10))
  rst_cli <- tr_raster(cli_rast_tif)
  expect_identical(tr_read(rst_r), tr_read(rst_cli))

  # 6. tr_zonal_stats vs terrio zonal-stats
  z <- tr_vector("POLYGON ((2 2, 4 2, 4 4, 2 4, 2 2))", crs = "EPSG:4326")
  tr_write(z, zones_fgb)
  r4 <- tr_raster(matrix(as.double(1:16), 4, 4, byrow = TRUE), ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:4326")
  tr_write(r4, zonal_src_tif)
  expect_identical(system2(cli, c("zonal-stats", shQuote(zones_fgb), shQuote(cli_zonal_fgb), "--raster", shQuote(zonal_src_tif), "--prefix", "raster1", "--stats", "count,min,max,mean,stddev", "--fractional")), 0L)
  zs_r <- as.data.frame(tr_zonal_stats(z, r4, stats = c("count", "min", "max", "mean", "stddev"), fractional = TRUE))
  zs_cli <- as.data.frame(tr_vector(cli_zonal_fgb))
  expect_equal(zs_r, zs_cli, tolerance = 1e-12)

  # 7. tr_fill_nodata vs terrio fill-nodata
  fill_src_tif <- tempfile(fileext = ".tif")
  cli_fill_tif <- tempfile(fileext = ".tif")
  on.exit(unlink(c(fill_src_tif, cli_fill_tif)), add = TRUE)
  r_fill <- tr_raster(
    matrix(c(0, 1, 2, 3, -9999, 5, 6, 7, 8), 3, 3, byrow = TRUE),
    ext = c(xmin = 0, ymin = 0, xmax = 3, ymax = 3),
    crs = "EPSG:32610",
    nodata = -9999,
    datatype = "float32"
  )
  tr_write(r_fill, fill_src_tif)
  expect_identical(system2(cli, c("fill-nodata", shQuote(fill_src_tif), shQuote(cli_fill_tif), "--md", "1")), 0L)
  fill_r <- tr_fill_nodata(r_fill, max_distance = 1)
  fill_cli <- tr_raster(cli_fill_tif)
  expect_equal(tr_read(fill_r), tr_read(fill_cli), tolerance = 1e-6)

  # 8. tr_polygonize vs terrio polygonize
  poly_src_tif <- tempfile(fileext = ".tif")
  cli_poly_fgb <- tempfile(fileext = ".fgb")
  on.exit(unlink(c(poly_src_tif, cli_poly_fgb)), add = TRUE)
  r_poly <- tr_raster(
    matrix(c(1, 1, 2, 1, 1, 2, 3, 3, 3), 3, 3, byrow = TRUE),
    ext = c(xmin = 0, ymin = 0, xmax = 3, ymax = 3),
    crs = "EPSG:32610",
    datatype = "int16"
  )
  tr_write(r_poly, poly_src_tif)
  expect_identical(system2(cli, c("polygonize", shQuote(poly_src_tif), shQuote(cli_poly_fgb), "--field", "v")), 0L)
  poly_r <- tr_polygonize(r_poly, field_name = "v")
  poly_cli <- tr_vector(cli_poly_fgb)
  expect_identical(nrow(as.data.frame(poly_r)), nrow(as.data.frame(poly_cli)))
  expect_identical(sort(as.data.frame(poly_r)$v), sort(as.data.frame(poly_cli)$v))

  # 9. tr_clip_vector vs terrio vector-clip
  vc_src_fgb <- tempfile(fileext = ".fgb")
  cli_vc_fgb <- tempfile(fileext = ".fgb")
  on.exit(unlink(c(vc_src_fgb, cli_vc_fgb)), add = TRUE)
  v_src <- tr_vector(
    c("POLYGON ((0 0, 10 0, 10 10, 0 10, 0 0))", "POLYGON ((20 20, 25 20, 25 25, 20 25, 20 20))"),
    attrs = data.frame(id = c(1L, 2L)),
    crs = "EPSG:4326"
  )
  tr_write(v_src, vc_src_fgb)
  expect_identical(
    system2(cli, c("vector-clip", shQuote(vc_src_fgb), shQuote(cli_vc_fgb), "--bbox", "2,2,8,8")),
    0L
  )
  vc_r <- tr_clip_vector(v_src, ext = c(xmin = 2, ymin = 2, xmax = 8, ymax = 8))
  vc_cli <- tr_vector(cli_vc_fgb)
  expect_identical(dim(vc_r), dim(vc_cli))
  expect_identical(as.data.frame(vc_r)$id, as.data.frame(vc_cli)$id)
  expect_equal(as.numeric(tr_bounds(vc_r)), as.numeric(tr_bounds(vc_cli)), tolerance = 1e-9)

  # 10. tr_mosaic vs terrio mosaic
  m1_tif <- tempfile(fileext = ".tif")
  m2_tif <- tempfile(fileext = ".tif")
  cli_mos_tif <- tempfile(fileext = ".tif")
  on.exit(unlink(c(m1_tif, m2_tif, cli_mos_tif)), add = TRUE)
  r_m1 <- tr_raster(matrix(1:4, 2, 2, byrow = TRUE), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:32610")
  r_m2 <- tr_raster(matrix(5:8, 2, 2, byrow = TRUE), ext = c(xmin = 2, ymin = 0, xmax = 4, ymax = 2), crs = "EPSG:32610")
  tr_write(r_m1, m1_tif)
  tr_write(r_m2, m2_tif)
  expect_identical(system2(cli, c("mosaic", shQuote(m1_tif), shQuote(m2_tif), shQuote(cli_mos_tif))), 0L)
  mos_r <- tr_mosaic(c(m1_tif, m2_tif))
  mos_cli <- tr_raster(cli_mos_tif)
  expect_identical(tr_read(mos_r), tr_read(mos_cli))
  expect_identical(as.numeric(tr_bounds(mos_r)), as.numeric(tr_bounds(mos_cli)))

  # 11. tr_mosaic_multidim vs terrio mdmosaic
  d1 <- tempfile()
  d2 <- tempfile()
  dir.create(d1)
  dir.create(d2)
  z1 <- file.path(d1, "tile.zarr")
  z2 <- file.path(d2, "tile.zarr")
  cli_md_zarr <- tempfile(fileext = ".zarr")
  on.exit(unlink(c(d1, d2, cli_md_zarr), recursive = TRUE), add = TRUE)
  r_m1 <- tr_raster(matrix(c(1, 2, 3, 4), 2, 2, byrow = TRUE), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:4326")
  r_m2 <- tr_raster(matrix(c(20, 30, 40, 50), 2, 2, byrow = TRUE), ext = c(xmin = 1, ymin = 0, xmax = 3, ymax = 2), crs = "EPSG:4326")
  tr_write(r_m1, z1, driver = "Zarr")
  tr_write(r_m2, z2, driver = "Zarr")
  expect_identical(system2(cli, c("mdmosaic", shQuote(z1), shQuote(z2), shQuote(cli_md_zarr))), 0L)
  md_r <- tr_mosaic_multidim(c(z1, z2))
  md_cli <- tr_multidim(cli_md_zarr)
  expect_identical(sort(tr_arrays(md_r)), sort(tr_arrays(md_cli)))
  expect_identical(sort(tr_arrays(md_r)), c("/X", "/Y", "/tile"))
  for (arr_nm in c("/tile", "/X", "/Y")) {
    expect_identical(as.array(md_r[[arr_nm]]), as.array(md_cli[[arr_nm]]))
  }
  expect_identical(dim(md_r[["/tile"]]), c(2L, 3L))
  expect_equal(unname(as.array(md_r[["/tile"]])), matrix(c(1, 20, 30, 3, 40, 50), 2, 3, byrow = TRUE))

  # 12. tr_warp with GCPs and RPCs vs terrio warp
  gcp_raw_tif <- tempfile(fileext = ".tif")
  gcp_vrt <- tempfile(fileext = ".vrt")
  cli_gcp_tif <- tempfile(fileext = ".tif")
  rpc_tif <- tempfile(fileext = ".tif")
  rpc_txt <- paste0(tools::file_path_sans_ext(rpc_tif), "_RPC.TXT")
  cli_rpc_tif <- tempfile(fileext = ".tif")
  on.exit(unlink(c(gcp_raw_tif, gcp_vrt, cli_gcp_tif, rpc_tif, rpc_txt, cli_rpc_tif)), add = TRUE)
  r_raw <- tr_raster(matrix(as.double(1:16), 4, 4, byrow = TRUE), datatype = "float64")
  tr_write(r_raw, gcp_raw_tif, creation_options = c(GEOREFERENCED = "NO"))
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
    '      <SourceFilename relativeToVRT="0">', gcp_raw_tif, '</SourceFilename>\n',
    '      <SourceBand>1</SourceBand>\n',
    '    </SimpleSource>\n',
    '  </VRTRasterBand>\n',
    '</VRTDataset>\n'
  )
  writeLines(vrt_xml, gcp_vrt)
  expect_identical(
    system2(cli, c("warp", shQuote(gcp_vrt), shQuote(cli_gcp_tif), "--to", "METHOD=GCP_POLYNOMIAL", "--order", "1")),
    0L
  )
  wg_r <- tr_warp(tr_raster(gcp_vrt), order = 1L, gcp_method = "polynomial")
  wg_cli <- tr_raster(cli_gcp_tif)
  expect_equal(tr_read(wg_r), tr_read(wg_cli), tolerance = 1e-12)
  expect_equal(as.numeric(tr_bounds(wg_r)), as.numeric(tr_bounds(wg_cli)), tolerance = 1e-9)

  tr_write(tr_raster(matrix(as.double(1:16), 4, 4, byrow = TRUE), ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:32610"), rpc_tif)
  writeLines(c(
    "ERR_BIAS: -1", "ERR_RAND: -1",
    "LINE_OFF: 2", "SAMP_OFF: 2", "LAT_OFF: 45", "LONG_OFF: 10", "HEIGHT_OFF: 0",
    "LINE_SCALE: 2", "SAMP_SCALE: 2", "LAT_SCALE: 0.02", "LONG_SCALE: 0.02", "HEIGHT_SCALE: 500",
    "LINE_NUM_COEFF_1: 0", "LINE_NUM_COEFF_2: 0", "LINE_NUM_COEFF_3: -1", paste0("LINE_NUM_COEFF_", 4:20, ": 0"),
    "LINE_DEN_COEFF_1: 1", paste0("LINE_DEN_COEFF_", 2:20, ": 0"),
    "SAMP_NUM_COEFF_1: 0", "SAMP_NUM_COEFF_2: 1", paste0("SAMP_NUM_COEFF_", 3:20, ": 0"),
    "SAMP_DEN_COEFF_1: 1", paste0("SAMP_DEN_COEFF_", 2:20, ": 0")
  ), rpc_txt)
  expect_identical(
    system2(cli, c("warp", shQuote(rpc_tif), shQuote(cli_rpc_tif), "--rpc", "--tr", "0.01", "0.01")),
    0L
  )
  wr_r <- tr_warp(tr_raster(rpc_tif), rpc = TRUE, res = 0.01, warp_options = c(SOURCE_EXTRA = "5"))
  wr_cli <- tr_raster(cli_rpc_tif)
  expect_equal(tr_read(wr_r), tr_read(wr_cli), tolerance = 1e-12)
  expect_equal(as.numeric(tr_bounds(wr_r)), as.numeric(tr_bounds(wr_cli)), tolerance = 1e-9)
})
