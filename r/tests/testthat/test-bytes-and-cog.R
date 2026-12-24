# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

test_that("tr_to_bytes() and tr_open_bytes() round-trip GeoTIFF and COG rasters", {
  m <- matrix(as.double(1:64), 8, 8, byrow = TRUE)
  r <- tr_raster(m, ext = c(xmin = 0, ymin = 0, xmax = 8, ymax = 8), crs = "EPSG:4326", names = "elev")

  tif_bytes <- tr_to_bytes(r, "test.tif")
  expect_type(tif_bytes, "raw")
  expect_gt(length(tif_bytes), 0L)

  r_eager <- tr_open_bytes(tif_bytes, "test.tif", lazy = FALSE)
  expect_s3_class(r_eager, "terrio_rast")
  expect_identical(dim(r_eager), c(8L, 8L, 1L))
  expect_equal(as.numeric(tr_read(r_eager)), as.numeric(tr_read(r)))

  r_lazy <- tr_open_bytes(tif_bytes, "test.tif", lazy = TRUE)
  expect_identical(names(r_lazy), "elev")
  expect_equal(as.numeric(tr_read(tr_read_window(r_lazy, 2L, 2L, 3L, 3L))),
               as.numeric(tr_read(r)[2:4, 2:4, 1L]))

  rds_file <- tempfile(fileext = ".rds")
  on.exit(unlink(rds_file), add = TRUE)
  saveRDS(r_lazy, rds_file)
  r_rehydrated <- readRDS(rds_file)
  expect_equal(as.numeric(tr_read(r_rehydrated)), as.numeric(tr_read(r)))

  r_big <- tr_raster(matrix(as.double(seq_len(600 * 600)), 600, 600, byrow = TRUE),
                     ext = c(xmin = 0, ymin = 0, xmax = 600, ymax = 600), crs = "EPSG:4326")
  cog_bytes <- tr_to_bytes(r_big, "cog.tif", cog = TRUE, tile_size = 256L, overviews = c(2L))
  r_cog <- tr_open_bytes(cog_bytes, "cog.tif", lazy = TRUE)
  expect_true(nrow(tr_overviews(r_cog)) >= 1L)

  # Re-encoding a lazily opened COG without explicit `overviews` copies source overviews like tr_write().
  tf_cog_copy <- tempfile(fileext = ".tif")
  on.exit(unlink(tf_cog_copy), add = TRUE)
  tr_write(r_cog, tf_cog_copy, cog = TRUE)
  cog_copy_bytes <- tr_to_bytes(r_cog, "cog_copy.tif", cog = TRUE)
  r_cog_file <- tr_raster(tf_cog_copy, lazy = TRUE)
  r_cog_bytes <- tr_open_bytes(cog_copy_bytes, "cog_copy.tif", lazy = TRUE)
  expect_identical(nrow(tr_overviews(r_cog_bytes)), nrow(tr_overviews(r_cog_file)))
  expect_true(tr_validate_cog(cog_copy_bytes, strict = TRUE)$is_valid)
})

test_that("tr_to_bytes() and tr_open_bytes() round-trip vector formats including multi-layer GPKG and zipped Shapefile", {
  pts <- tr_vector(data.frame(x = c(-99.1, -98.5), y = c(19.4, 20.1), name = c("a", "b")), crs = "EPSG:4326")

  for (ext in c("pts.geojson", "pts.fgb", "pts.gpkg", "pts.shp.zip")) {
    buf <- tr_to_bytes(pts, ext)
    expect_type(buf, "raw")
    expect_gt(length(buf), 0L)
    back <- tr_open_bytes(buf, ext)
    expect_s3_class(back, "terrio_vect")
    expect_identical(dim(back), c(2L, 1L))
    expect_identical(sort(as.data.frame(back)$name), c("a", "b"))
  }

  kml_raw <- charToRaw(paste0(
    '<?xml version="1.0" encoding="UTF-8"?>',
    '<kml xmlns="http://www.opengis.net/kml/2.2"><Document>',
    '<Folder><name>layer_a</name><Placemark><name>a</name><Point><coordinates>0,0</coordinates></Point></Placemark></Folder>',
    '<Folder><name>layer_b</name><Placemark><name>b</name><Point><coordinates>1,1</coordinates></Point></Placemark></Folder>',
    '</Document></kml>'
  ))
  multi <- tr_open_bytes(kml_raw, "multi.kml")
  expect_identical(tr_list_layers(multi), c("layer_a", "layer_b"))

  gpkg_all <- tr_to_bytes(multi, "all.gpkg", all_layers = TRUE)
  expect_identical(tr_list_layers(tr_open_bytes(gpkg_all, "all.gpkg")), c("layer_a", "layer_b"))

  gpkg_one <- tr_to_bytes(multi, "one.gpkg", all_layers = FALSE)
  expect_identical(tr_list_layers(tr_open_bytes(gpkg_one, "one.gpkg")), "layer_a")

  expect_error(
    tr_open_bytes(tr_to_bytes(pts, "pts.geojson"), "pts.geojson", lazy = TRUE),
    "vector dataset, not a raster"
  )
  expect_error(tr_to_bytes(pts, "pts.gpkg", creation_options = c(NO_SUCH_OPT = "1")))
})

test_that("tr_validate_cog() validates COG paths and raw bytes under rio-cogeo and gdal profiles", {
  m <- matrix(as.double(seq_len(600 * 600)), 600, 600, byrow = TRUE)
  r <- tr_raster(m, ext = c(xmin = 0, ymin = 0, xmax = 600, ymax = 600), crs = "EPSG:4326")

  tf_cog <- tempfile(fileext = ".tif")
  tf_strip <- tempfile(fileext = ".tif")
  on.exit(unlink(c(tf_cog, tf_strip)), add = TRUE)

  tr_write(r, tf_cog, cog = TRUE, tile_size = 256L, overviews = c(2L))
  tr_write(r, tf_strip, driver = "GTiff")

  res_cog <- tr_validate_cog(tf_cog)
  expect_true(res_cog$is_valid)
  expect_identical(res_cog$errors, character(0))

  cog_bytes <- tr_to_bytes(r, "valid.tif", cog = TRUE, tile_size = 256L, overviews = c(2L))
  expect_true(tr_validate_cog(cog_bytes)$is_valid)
  expect_true(tr_validate_cog(cog_bytes, profile = "gdal", full_check = TRUE)$is_valid)
  expect_true(tr_validate_cog(cog_bytes, profile = "gdal", full_check = FALSE)$is_valid)

  res_strip <- tr_validate_cog(tf_strip)
  expect_false(res_strip$is_valid)
  expect_gt(length(res_strip$errors), 0L)

  tiled_no_ovr <- tr_to_bytes(
    r,
    "tiled_no_ovr.tif",
    driver = "GTiff",
    creation_options = c(TILED = "YES", BLOCKXSIZE = "256", BLOCKYSIZE = "256")
  )
  res_loose <- tr_validate_cog(tiled_no_ovr, strict = FALSE)
  expect_true(res_loose$is_valid)
  expect_gt(length(res_loose$warnings), 0L)
  res_strict <- tr_validate_cog(tiled_no_ovr, strict = TRUE)
  expect_false(res_strict$is_valid)

  expect_error(tr_validate_cog(r), "not a `terrio_rast`")
})

test_that("rasters opened whole keep the mask of their file", {
  path <- tempfile(fileext = ".tif")
  out <- tempfile(fileext = ".tif")
  rds <- tempfile(fileext = ".rds")
  msk <- tempfile(fileext = ".tif")
  on.exit(unlink(c(path, paste0(path, ".msk"), out, paste0(out, ".msk"), rds, msk)))
  ext <- c(xmin = 5e5, ymin = 4e6, xmax = 5e5 + 80, ymax = 4e6 + 80)
  values <- matrix(as.numeric(1:64), 8, byrow = TRUE)
  tr_write(tr_raster(values, ext = ext, crs = "EPSG:32631"), path)
  expect_identical(unname(as.matrix(tr_raster(path, lazy = FALSE))), values)
  valid <- matrix(255, 8, 8)
  valid[3:4, 3:4] <- 0
  tr_write(tr_raster(valid, ext = ext, datatype = "uint8"), msk)
  file.rename(msk, paste0(path, ".msk"))
  masked <- ifelse(valid == 0, NA, values)

  bytes <- tr_to_bytes(tr_raster(path))
  for (r in list(
    tr_raster(path, lazy = FALSE), tr_raster(bytes, lazy = FALSE),
    tr_open_bytes(bytes, "a.tif"), tr_open_bytes(bytes, "a.tif", lazy = TRUE)
  )) {
    expect_identical(unname(as.matrix(r)), masked)
    expect_identical(unname(as.matrix(tr_raster(tr_to_bytes(r)))), masked)
    tr_write(r, out, overwrite = TRUE)
    expect_identical(unname(as.matrix(tr_raster(out))), masked)
    # Windows and crops keep the mask of their pixels.
    for (unscale in c(TRUE, FALSE)) {
      window <- tr_read_window(r, col = 2, row = 3, width = 4, height = 5, unscale = unscale)
      expect_identical(unname(as.matrix(window)), masked[3:7, 2:5])
    }
    clipped <- tr_clip(r, c(xmin = 5e5 + 10, ymin = 4e6, xmax = 5e5 + 40, ymax = 4e6 + 70))
    expect_identical(unname(as.matrix(clipped)), masked[2:8, 2:4])
    saveRDS(r, rds)
    expect_identical(unname(as.matrix(readRDS(rds))), masked)
    names(r) <- "elev"
    expect_identical(unname(as.matrix(r)), masked)
    expect_identical(names(r), "elev")
  }
  expect_output(print(tr_raster(path, lazy = FALSE)), "in-memory")
})

test_that("tr_read_window(unscale = TRUE) preserves integer dtype when no band is scaled", {
  d <- tempfile("terrio_win_dtype_")
  dir.create(d)
  on.exit(unlink(d, recursive = TRUE), add = TRUE)

  u8_path <- file.path(d, "u8.tif")
  r_u8 <- tr_raster(matrix(c(1, 2, 3, 255), 2, 2, byrow = TRUE), datatype = "uint8", nodata = 255)
  tr_write(r_u8, u8_path)
  w_u8 <- tr_read_window(tr_raster(u8_path), col = 1L, row = 1L, width = 2L, height = 2L, unscale = TRUE)
  expect_identical(terrio:::.env_field(w_u8, "handle")$data_type(), "uint8")
  expect_identical(tr_info(w_u8)$bands$nodata, 255)
  expect_equal(as.numeric(as.matrix(w_u8)), c(1, 3, 2, NA))

  i16_path <- file.path(d, "i16.tif")
  arr <- array(c(10, 20, 30, 40, 100, 200, 300, 400), dim = c(2L, 2L, 2L))
  r_i16 <- tr_raster(arr, datatype = "int16")
  tr_write(r_i16, i16_path)

  w_plain <- tr_read_window(tr_raster(i16_path), col = 1L, row = 1L, width = 2L, height = 2L, unscale = TRUE)
  expect_identical(terrio:::.env_field(w_plain, "handle")$data_type(), "int16")

  writeLines(c(
    "<PAMDataset>",
    "  <PAMRasterBand band=\"2\">",
    "    <Scale>0.01</Scale>",
    "    <Offset>-1</Offset>",
    "  </PAMRasterBand>",
    "</PAMDataset>"
  ), paste0(i16_path, ".aux.xml"))

  r_scaled <- tr_raster(i16_path)
  w_b1 <- tr_read_window(r_scaled, col = 1L, row = 1L, width = 2L, height = 2L, bands = 1L, unscale = TRUE)
  expect_identical(terrio:::.env_field(w_b1, "handle")$data_type(), "int16")

  w_b2_raw <- tr_read_window(r_scaled, col = 1L, row = 1L, width = 2L, height = 2L, bands = 2L, unscale = FALSE)
  expect_identical(terrio:::.env_field(w_b2_raw, "handle")$data_type(), "int16")

  w_b2 <- tr_read_window(r_scaled, col = 1L, row = 1L, width = 2L, height = 2L, bands = 2L, unscale = TRUE)
  expect_identical(terrio:::.env_field(w_b2, "handle")$data_type(), "float64")
  expect_equal(as.numeric(as.matrix(w_b2)), c(100, 200, 300, 400) * 0.01 - 1)
})
