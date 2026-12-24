# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

test_that("PMTiles and MBTiles vector archives support open_options and readRDS() persistence", {
  pts <- tr_vector(
    c("POINT (-99.1332 19.4326)", "POINT (-98.2063 19.0414)", "POINT (-97.0958 18.8505)"),
    attrs = data.frame(id = 1:3, city = c("CDMX", "Puebla", "Orizaba")),
    crs = "EPSG:4326"
  )

  for (ext in c(".pmtiles", ".mbtiles")) {
    tf <- tempfile(fileext = ext)
    on.exit(unlink(tf), add = TRUE)
    tr_write(pts, tf, creation_options = c(MINZOOM = "0", MAXZOOM = "5"))

    v_default <- tr_vector(tf)
    expect_identical(tr_crs(v_default)$epsg, 3857L)
    expect_identical(nrow(as.data.frame(v_default)), 3L)

    v_z0 <- tr_vector(tf, open_options = c(ZOOM_LEVEL = "0", CLIP = "NO"))
    expect_identical(tr_crs(v_z0)$epsg, 3857L)
    expect_identical(nrow(as.data.frame(v_z0)), 3L)
    # Zoom 0 quantizes coordinates much more coarsely than zoom 5, producing distinct bounds.
    expect_false(isTRUE(all.equal(unclass(tr_bounds(v_z0)), unclass(tr_bounds(v_default)))))

    raw_bytes <- readBin(tf, "raw", file.info(tf)$size)
    v_raw <- tr_vector(raw_bytes, name = paste0("mem", ext), open_options = "ZOOM_LEVEL=0")
    expect_identical(nrow(as.data.frame(v_raw)), 3L)
    expect_identical(tr_bounds(v_raw), tr_bounds(v_z0))

    rds <- tempfile(fileext = ".rds")
    on.exit(unlink(rds), add = TRUE)
    saveRDS(v_z0, rds)
    v_rehydrated <- readRDS(rds)
    expect_true(terrio:::.tr_xptr_dead(terrio:::.env_field(v_rehydrated, "handle")))
    expect_identical(nrow(as.data.frame(v_rehydrated)), 3L)
    expect_identical(tr_bounds(v_rehydrated), tr_bounds(v_z0))

    # Rehydrating after metadata cloning (tr_assign_crs) must preserve open_options too.
    v_assigned <- tr_assign_crs(v_z0, "EPSG:3857")
    rds_assigned <- tempfile(fileext = ".rds")
    on.exit(unlink(rds_assigned), add = TRUE)
    saveRDS(v_assigned, rds_assigned)
    v_assigned_rehydrated <- readRDS(rds_assigned)
    expect_true(terrio:::.tr_xptr_dead(terrio:::.env_field(v_assigned_rehydrated, "handle")))
    expect_identical(tr_bounds(v_assigned_rehydrated), tr_bounds(v_z0))

    # Raw-backed vector rehydration preserves open_options too.
    rds_raw <- tempfile(fileext = ".rds")
    on.exit(unlink(rds_raw), add = TRUE)
    saveRDS(v_raw, rds_raw)
    v_raw_rehydrated <- readRDS(rds_raw)
    expect_true(terrio:::.tr_xptr_dead(terrio:::.env_field(v_raw_rehydrated, "handle")))
    expect_identical(tr_bounds(v_raw_rehydrated), tr_bounds(v_z0))

    expect_error(tr_vector(tf, open_options = c(UNKNOWN_OPT = "1")), "unknown open option")
  }

  # Named numeric creation_options and open_options coerce cleanly via .split_kv_options()
  pm_num <- tempfile(fileext = ".pmtiles")
  on.exit(unlink(pm_num), add = TRUE)
  tr_write(pts, pm_num, creation_options = c(MINZOOM = 0, MAXZOOM = 5))
  v_num <- tr_vector(pm_num, open_options = c(ZOOM_LEVEL = 0))
  expect_identical(tr_crs(v_num)$epsg, 3857L)
  expect_identical(nrow(as.data.frame(v_num)), 3L)
})

test_that("CSV open_options decode custom coordinate columns and validate invalid open_options", {
  skip_if_not_installed("jsonlite")
  csv_tf <- tempfile(fileext = ".csv")
  on.exit(unlink(csv_tf), add = TRUE)
  writeLines(c(
    "id,lon_custom,lat_custom",
    "1,-99.13,19.43",
    "2,-98.20,19.04"
  ), csv_tf)

  v_no_opts <- tr_vector(csv_tf)
  expect_identical(tr_info(v_no_opts)$layers$geometry_type[1L], "None")

  v_csv <- tr_vector(
    csv_tf,
    open_options = c(X_POSSIBLE_NAMES = "lon_custom", Y_POSSIBLE_NAMES = "lat_custom")
  )
  expect_identical(tr_info(v_csv)$layers$geometry_type[1L], "Point")
  expect_identical(nrow(as.data.frame(v_csv)), 2L)
  expect_equal(as.numeric(tr_bounds(v_csv)), c(-99.13, 19.04, -98.20, 19.43), tolerance = 1e-6)

  rds_csv <- tempfile(fileext = ".rds")
  on.exit(unlink(rds_csv), add = TRUE)
  saveRDS(v_csv, rds_csv)
  v_csv_rehydrated <- readRDS(rds_csv)
  expect_identical(tr_info(v_csv_rehydrated)$layers$geometry_type[1L], "Point")
  expect_identical(tr_bounds(v_csv_rehydrated), tr_bounds(v_csv))

  expect_error(tr_vector(csv_tf, open_options = "BAD_ENTRY"), "open_options")
  expect_error(tr_vector(csv_tf, open_options = NA_character_), "open_options")
  expect_error(tr_vector(csv_tf, open_options = 123), "open_options")
  expect_error(
    tr_vector(csv_tf, open_options = c(X_POSSIBLE_NAMES = "lon_custom", "Y_POSSIBLE_NAMES=lat_custom")),
    "mix named and unnamed"
  )
  expect_error(
    tr_vector(csv_tf, skip = 1L, open_options = c(OAPIF_SKIP_FEATURES = "2")),
    "conflicting `skip` and `OAPIF_SKIP_FEATURES`"
  )
  expect_error(
    tr_vector(csv_tf, max_features = 1L, open_options = c(OAPIF_MAX_FEATURES = "2")),
    "conflicting `max_features` and `OAPIF_MAX_FEATURES`"
  )
  expect_error(
    tr_vector(csv_tf, skip = 1L, open_options = c(OAPIF_SKIP_FEATURES = "abc")),
    "must be a nonnegative integer"
  )
  expect_error(
    tr_vector(csv_tf, max_features = 1L, open_options = c(OAPIF_MAX_FEATURES = "abc")),
    "must be a nonnegative integer"
  )
  # Matching values pass the conflict guard and reach core's OAPIF source check.
  expect_error(
    tr_vector(
      csv_tf,
      skip = 1L,
      max_features = 1L,
      open_options = c(OAPIF_SKIP_FEATURES = "1", OAPIF_MAX_FEATURES = "1")
    ),
    "OAPIF open options require an OAPIF: source"
  )
  expect_error(tr_vector("POINT (1 2)", open_options = c(ZOOM_LEVEL = "1")), "open_options")

  pts <- tr_vector("POINT (1 2)", crs = "EPSG:4326")
  expect_error(tr_vector(pts, open_options = c(ZOOM_LEVEL = "1")), "open_options")
})

test_that("PMTiles and MBTiles raster archives support overviews and lazy windowed reads", {
  skip_if_not_installed("jsonlite")
  r <- tr_raster(
    matrix(seq_len(64L * 64L) %% 255L, 64L, 64L, byrow = TRUE),
    ext = c(xmin = -11040000, ymin = 2190000, xmax = -11020000, ymax = 2210000),
    crs = "EPSG:3857",
    datatype = "uint8"
  )

  for (drv in c("PMTiles", "MBTiles")) {
    ext <- if (identical(drv, "PMTiles")) ".pmtiles" else ".mbtiles"
    tf <- tempfile(fileext = ext)
    on.exit(unlink(tf), add = TRUE)
    tr_write(r, tf, driver = drv, creation_options = c(MINZOOM = 8, MAXZOOM = 10))

    rt <- tr_raster(tf, lazy = TRUE)
    inf <- tr_info(rt)
    expect_identical(inf$driver, drv)
    expect_identical(tr_crs(rt)$epsg, 3857L)
    d <- dim(rt)
    expect_gt(d[1L], 0L)
    expect_gt(d[2L], 0L)
    expect_true(is.matrix(inf$overviews) && nrow(inf$overviews) >= 1L)

    win <- tr_read_window(rt, col = 1L, row = 1L, width = min(16L, d[2L]), height = min(16L, d[1L]))
    expect_identical(dim(win)[1L:2L], c(min(16L, d[1L]), min(16L, d[2L])))

    ov <- tr_overviews(rt)
    expect_gte(nrow(ov), 1L)
    ovr <- tr_read_window(
      rt,
      col = 1L,
      row = 1L,
      width = min(16L, ov$width[1L]),
      height = min(16L, ov$height[1L]),
      overview = ov$level[1L]
    )
    expect_identical(dim(ovr)[1L:2L], c(min(16L, ov$height[1L]), min(16L, ov$width[1L])))
  }
})
