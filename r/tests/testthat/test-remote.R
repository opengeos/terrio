# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

.start_range_server <- function(root_dir) {
  srv_script <- tempfile(fileext = ".R")
  cfg_rds <- tempfile(fileext = ".rds")
  ready_file <- tempfile(fileext = ".ready")
  done_file <- tempfile(fileext = ".done")
  port_cand <- sample(39000:49000, 1L)

  saveRDS(list(
    root_dir = normalizePath(root_dir, winslash = "/", mustWork = TRUE),
    ready_file = ready_file,
    done_file = done_file,
    port = port_cand
  ), cfg_rds)

  writeLines(c(
    'cfg <- readRDS(commandArgs(trailingOnly = TRUE)[1L])',
    'root_dir <- cfg$root_dir',
    'ready_file <- cfg$ready_file',
    'done_file <- cfg$done_file',
    'port <- as.integer(cfg$port)',
    'srv <- NULL',
    'for (p in seq(port, port + 50L)) {',
    '  srv <- tryCatch(serverSocket(p), error = function(e) NULL)',
    '  if (!is.null(srv)) { port <- p; break }',
    '}',
    'if (is.null(srv)) stop("Failed to bind port")',
    'writeLines(c(as.character(Sys.getpid()), as.character(port)), ready_file)',
    'tryCatch({',
    't0 <- Sys.time()',
    'repeat {',
    '  if (as.numeric(difftime(Sys.time(), t0, units = "secs")) > 90) break',
    '  con <- tryCatch(socketAccept(srv, blocking = TRUE, open = "r+b", timeout = 1), error = function(e) NULL)',
    '  if (is.null(con)) next',
    '  lines <- character()',
    '  repeat {',
    '    ln <- tryCatch(readLines(con, n = 1L, warn = FALSE), error = function(e) character())',
    '    if (!length(ln) || !nzchar(ln)) break',
    '    lines <- c(lines, ln)',
    '  }',
    '  if (!length(lines)) { try(close(con), silent = TRUE); next }',
    '  parts <- strsplit(lines[1L], " ", fixed = TRUE)[[1L]]',
    '  method <- parts[1L]',
    '  rel <- sub("^/", "", sub("\\\\?.*$", "", parts[2L]))',
    '  if (identical(rel, "__shutdown__")) {',
    '    writeBin(charToRaw("HTTP/1.1 200 OK\\r\\nContent-Length: 0\\r\\nConnection: close\\r\\n\\r\\n"), con)',
    '    try(close(con), silent = TRUE)',
    '    break',
    '  }',
    '  if (startsWith(rel, "auth/")) {',
    '    auth_hdr <- grep("^Authorization:", lines, ignore.case = TRUE, value = TRUE)',
    '    if (!length(auth_hdr) || !identical(trimws(sub("^Authorization:", "", auth_hdr[1L], ignore.case = TRUE)), "Bearer r-secret")) {',
    '      writeBin(charToRaw("HTTP/1.1 403 Forbidden\\r\\nContent-Length: 0\\r\\nConnection: close\\r\\n\\r\\n"), con)',
    '      try(close(con), silent = TRUE)',
    '      next',
    '    }',
    '    rel <- sub("^auth/", "", rel)',
    '  }',
    '  if (!nzchar(rel) || grepl("(^|/)\\\\.\\\\.(/|$)", rel) || grepl("\\\\\\\\", rel)) {',
    '    writeBin(charToRaw("HTTP/1.1 403 Forbidden\\r\\nContent-Length: 0\\r\\nConnection: close\\r\\n\\r\\n"), con)',
    '    try(close(con), silent = TRUE)',
    '    next',
    '  }',
    '  fpath <- file.path(root_dir, rel)',
    '  norm_f <- tryCatch(normalizePath(fpath, winslash = "/", mustWork = TRUE), error = function(e) "")',
    '  if (!nzchar(norm_f) || !startsWith(norm_f, paste0(root_dir, "/")) || dir.exists(norm_f)) {',
    '    writeBin(charToRaw("HTTP/1.1 404 Not Found\\r\\nContent-Length: 0\\r\\nConnection: close\\r\\n\\r\\n"), con)',
    '    try(close(con), silent = TRUE)',
    '    next',
    '  }',
    '  sz <- as.numeric(file.info(norm_f)$size)',
    '  etag <- sprintf("\\"%d\\"", as.integer(sz))',
    '  rng_hdr <- grep("^Range:", lines, ignore.case = TRUE, value = TRUE)',
    '  if (identical(method, "HEAD")) {',
    '    hdr <- sprintf("HTTP/1.1 200 OK\\r\\nAccept-Ranges: bytes\\r\\nETag: %s\\r\\nContent-Length: %d\\r\\nConnection: close\\r\\n\\r\\n", etag, as.integer(sz))',
    '    writeBin(charToRaw(hdr), con)',
    '  } else if (length(rng_hdr) && grepl("bytes=[0-9]+-[0-9]*", rng_hdr[1L])) {',
    '    spec <- sub("^bytes=", "", trimws(sub("^Range:", "", rng_hdr[1L], ignore.case = TRUE)))',
    '    bounds <- strsplit(spec, "-", fixed = TRUE)[[1L]]',
    '    s0 <- as.numeric(bounds[1L])',
    '    if (is.na(s0) || s0 < 0 || s0 >= sz) {',
    '      hdr <- sprintf("HTTP/1.1 416 Range Not Satisfiable\\r\\nContent-Range: bytes */%d\\r\\nContent-Length: 0\\r\\nConnection: close\\r\\n\\r\\n", as.integer(sz))',
    '      writeBin(charToRaw(hdr), con)',
    '    } else {',
    '      e0 <- if (length(bounds) >= 2L && nzchar(bounds[2L])) min(as.numeric(bounds[2L]), sz - 1) else sz - 1',
    '      len <- as.integer(e0 - s0 + 1)',
    '      f <- file(norm_f, "rb")',
    '      seek(f, where = s0, origin = "start")',
    '      body <- readBin(f, "raw", n = len)',
    '      close(f)',
    '      hdr <- sprintf("HTTP/1.1 206 Partial Content\\r\\nAccept-Ranges: bytes\\r\\nETag: %s\\r\\nContent-Range: bytes %d-%d/%d\\r\\nContent-Length: %d\\r\\nConnection: close\\r\\n\\r\\n", etag, as.integer(s0), as.integer(e0), as.integer(sz), len)',
    '      writeBin(charToRaw(hdr), con)',
    '      writeBin(body, con)',
    '    }',
    '  } else {',
    '    body <- readBin(norm_f, "raw", n = as.integer(sz))',
    '    hdr <- sprintf("HTTP/1.1 200 OK\\r\\nAccept-Ranges: bytes\\r\\nETag: %s\\r\\nContent-Length: %d\\r\\nConnection: close\\r\\n\\r\\n", etag, as.integer(sz))',
    '    writeBin(charToRaw(hdr), con)',
    '    writeBin(body, con)',
    '  }',
    '  try(close(con), silent = TRUE)',
    '}',
    '}, finally = { try(close(srv), silent = TRUE); writeLines("done", done_file) })'
  ), srv_script)

  rbin <- file.path(R.home("bin"), "Rscript")
  system2(rbin, c(shQuote(srv_script), shQuote(cfg_rds)), wait = FALSE)
  for (i in seq_len(80L)) {
    if (file.exists(ready_file) && length(readLines(ready_file, warn = FALSE)) >= 2L) break
    Sys.sleep(0.05)
  }
  if (!file.exists(ready_file) || length(readLines(ready_file, warn = FALSE)) < 2L) {
    stop("Local range test server failed to start.")
  }
  info <- readLines(ready_file, warn = FALSE)
  port <- as.integer(info[2L])
  list(
    pid = as.integer(info[1L]),
    port = port,
    cleanup = function() {
      tryCatch({
        u <- sprintf("http://127.0.0.1:%d/__shutdown__", port)
        suppressWarnings(readLines(u, warn = FALSE))
      }, error = function(e) NULL)
      for (i in seq_len(20L)) {
        if (file.exists(done_file)) break
        Sys.sleep(0.05)
      }
      if (!file.exists(done_file)) {
        suppressWarnings(tools::pskill(as.integer(info[1L])))
      }
      unlink(c(srv_script, cfg_rds, ready_file, done_file))
    }
  )
}

test_that("remote HTTP range reads, cache/options, and RDS rehydration work across formats", {
  srv_dir <- tempfile("terrio_http_")
  dir.create(srv_dir, recursive = TRUE)
  on.exit({
    tr_clear_path_specific_options()
    tr_clear_http_cache()
    tr_reset_network_stats()
    unlink(srv_dir, recursive = TRUE)
  }, add = TRUE)

  # 1. COG
  cog_file <- file.path(srv_dir, "big.tif")
  m <- matrix(as.double(seq_len(1024L * 1024L)), 1024L, 1024L, byrow = TRUE)
  r_src <- tr_raster(m, ext = c(xmin = 0, ymin = 0, xmax = 1024, ymax = 1024), crs = "EPSG:3857")
  tr_write(r_src, cog_file, cog = TRUE, tile_size = 256L, overviews = c(2L, 4L))

  # 2. FlatGeobuf & GeoParquet
  fgb_file <- file.path(srv_dir, "pts.fgb")
  pq_file <- file.path(srv_dir, "pts.parquet")
  df_pts <- data.frame(x = seq(-100, -80, length.out = 200), y = seq(10, 30, length.out = 200), id = seq_len(200))
  v_pts <- tr_vector(df_pts, crs = "EPSG:4326")
  tr_write(v_pts, fgb_file)
  tr_write(v_pts, pq_file)

  # 3. Zarr
  zarr_dir <- file.path(srv_dir, "cube.zarr")
  r_small <- tr_raster(matrix(1:16, 4, 4, byrow = TRUE), ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:4326")
  tr_write(r_small, zarr_dir, driver = "Zarr")

  # 4. PMTiles
  pm_file <- file.path(srv_dir, "pts.pmtiles")
  tr_write(tr_vector(df_pts[1:10, ], crs = "EPSG:4326"), pm_file)

  srv <- .start_range_server(srv_dir)
  on.exit(srv$cleanup(), add = TRUE, after = FALSE)
  base_url <- sprintf("http://127.0.0.1:%d", srv$port)

  # Path-specific options & longest-prefix precedence
  tr_clear_path_specific_options()
  tr_set_path_specific_option(base_url, "GDAL_HTTP_USERAGENT", "outer-agent")
  tr_set_path_specific_option(paste0(base_url, "/auth/"), "GDAL_HTTP_USERAGENT", "inner-agent")
  expect_identical(tr_get_path_specific_option(paste0(base_url, "/auth/big.tif"), "GDAL_HTTP_USERAGENT"), "inner-agent")
  expect_identical(tr_get_path_specific_option(paste0(base_url, "/big.tif"), "GDAL_HTTP_USERAGENT"), "outer-agent")
  tr_set_path_specific_option(paste0(base_url, "/auth/"), "GDAL_HTTP_USERAGENT", NULL)
  expect_identical(tr_get_path_specific_option(paste0(base_url, "/auth/big.tif"), "GDAL_HTTP_USERAGENT"), "outer-agent")
  tr_clear_path_specific_options(base_url)
  expect_true(is.na(tr_get_path_specific_option(paste0(base_url, "/big.tif"), "GDAL_HTTP_USERAGENT")))

  # Auth header delivery over HTTP
  auth_url <- paste0(base_url, "/auth/big.tif")
  expect_error(tr_raster(auth_url, lazy = TRUE))
  tr_set_path_specific_option(paste0(base_url, "/auth/"), "GDAL_HTTP_HEADERS", "Authorization: Bearer r-secret")
  r_auth <- tr_raster(auth_url, lazy = TRUE)
  expect_identical(dim(r_auth), c(1024L, 1024L, 1L))
  tr_clear_path_specific_options()

  # Lazy COG range read + network stats + tr_validate_cog + tr_info
  tr_clear_http_cache()
  tr_reset_network_stats()
  cog_url <- paste0(base_url, "/big.tif")
  r_remote <- tr_raster(cog_url, lazy = TRUE)
  expect_identical(dim(r_remote), c(1024L, 1024L, 1L))
  win <- tr_read_window(r_remote, col = 1L, row = 1L, width = 16L, height = 16L)
  expect_equal(tr_read(win)[, , 1L], m[1:16, 1:16])
  st <- tr_network_stats()
  expect_gte(st$request_count, 1)
  expect_lt(st$received_bytes, file.info(cog_file)$size)
  expect_gte(length(st$hosts), 1L)
  expect_gte(length(st$files), 1L)
  expect_true(isTRUE(tr_validate_cog(cog_url)$is_valid))
  expect_true(is.list(tr_info(cog_url)))

  # Bounded HTTP range fetches for every extent/region-scoped operation on a remote COG
  cog_size <- file.info(cog_file)$size
  small_ext <- c(xmin = 0, ymin = 992, xmax = 32, ymax = 1024)
  small_poly <- tr_vector("POLYGON ((4 996, 28 996, 28 1020, 4 1020, 4 996))", crs = "EPSG:3857")
  small_pts <- data.frame(x = c(8.5, 16.5), y = c(1015.5, 1007.5))
  expect_partial_cog_fetch <- function(run_fn) {
    tr_clear_http_cache()
    tr_reset_network_stats()
    r_op <- tr_raster(cog_url, lazy = TRUE)
    res <- run_fn(r_op)
    st_op <- tr_network_stats()
    expect_gte(st_op$request_count, 1)
    expect_lt(st_op$received_bytes, cog_size)
    res
  }

  expect_equal(expect_partial_cog_fetch(function(r_op) tr_read(tr_clip(r_op, small_ext))), tr_read(tr_clip(r_src, small_ext)))
  expect_equal(expect_partial_cog_fetch(function(r_op) tr_read(tr_clip(r_op, small_poly))), tr_read(tr_clip(r_src, small_poly)))
  expect_equal(
    expect_partial_cog_fetch(function(r_op) tr_read(tr_clip(r_op, small_poly, mask = TRUE))),
    tr_read(tr_clip(r_src, small_poly, mask = TRUE))
  )
  expect_equal(
    expect_partial_cog_fetch(function(r_op) tr_read(tr_warp(r_op, ext = small_ext, res = 1))),
    tr_read(tr_warp(r_src, ext = small_ext, res = 1))
  )
  warp_dst <- tempfile(fileext = ".tif")
  on.exit(unlink(warp_dst), add = TRUE)
  expect_equal(
    expect_partial_cog_fetch(function(r_op) tr_read(tr_warp(r_op, ext = small_ext, res = 1, dst = warp_dst))),
    tr_read(tr_warp(r_src, ext = small_ext, res = 1))
  )
  expect_equal(
    expect_partial_cog_fetch(function(r_op) tr_read(tr_warp(r_op, "EPSG:4326", ext = small_ext, ext_crs = "EPSG:3857"))),
    tr_read(tr_warp(r_src, "EPSG:4326", ext = small_ext, ext_crs = "EPSG:3857"))
  )
  expect_equal(
    as.data.frame(expect_partial_cog_fetch(function(r_op) tr_zonal_stats(small_poly, r_op, stats = c("count", "mean")))),
    as.data.frame(tr_zonal_stats(small_poly, r_src, stats = c("count", "mean")))
  )
  expect_equal(
    expect_partial_cog_fetch(function(r_op) tr_sample(r_op, small_pts, position_crs = "dataset")),
    tr_sample(r_src, small_pts, position_crs = "dataset")
  )
  expect_equal(expect_partial_cog_fetch(function(r_op) tr_read(r_op[1:16, 1:16])), tr_read(r_src[1:16, 1:16]))

  # FlatGeobuf & GeoParquet remote spatial filter + tr_list_layers
  fgb_url <- paste0(base_url, "/pts.fgb")
  v_fgb <- tr_vector(fgb_url, ext = c(xmin = -100, ymin = 10, xmax = -98, ymax = 12))
  expect_gt(nrow(as.data.frame(v_fgb)), 0L)
  expect_lt(nrow(as.data.frame(v_fgb)), 200L)
  expect_gte(length(tr_list_layers(fgb_url)), 1L)

  pq_url <- paste0(base_url, "/pts.parquet")
  v_pq <- tr_vector(pq_url, ext = c(xmin = -100, ymin = 10, xmax = -98, ymax = 12))
  expect_gt(nrow(as.data.frame(v_pq)), 0L)
  expect_lt(nrow(as.data.frame(v_pq)), 200L)

  # Zarr remote read via tr_raster() and tr_multidim()
  zarr_url <- paste0(base_url, "/cube.zarr")
  r_zarr <- tr_raster(zarr_url)
  expect_equal(as.numeric(tr_read(r_zarr)), as.numeric(tr_read(r_small)))
  md_zarr <- tr_multidim(zarr_url)
  expect_s3_class(md_zarr, "terrio_mdim")
  expect_gt(length(tr_arrays(md_zarr)), 0L)

  # PMTiles remote read
  v_pm <- tr_vector(paste0(base_url, "/pts.pmtiles"))
  expect_identical(tr_crs(v_pm)$epsg, 3857L)
  expect_gt(nrow(as.data.frame(v_pm)), 0L)

  # RDS rehydration on remote raster & vector
  rds_r <- tempfile(fileext = ".rds")
  rds_v <- tempfile(fileext = ".rds")
  on.exit(unlink(c(rds_r, rds_v)), add = TRUE)
  saveRDS(r_remote, rds_r)
  saveRDS(v_fgb, rds_v)
  expect_identical(dim(readRDS(rds_r)), c(1024L, 1024L, 1L))
  expect_identical(nrow(as.data.frame(readRDS(rds_v))), nrow(as.data.frame(v_fgb)))

  # Input validation guards
  expect_error(tr_set_path_specific_option("", "K", "V"), "prefix")
  expect_error(tr_set_path_specific_option("http://example.com", " ", "V"), "key")
  expect_error(tr_set_path_specific_option("http://example.com", "K", NA_character_), "value")
  expect_error(tr_get_path_specific_option("", "K"), "path")
  expect_error(tr_get_path_specific_option("http://example.com", NA_character_), "key")
  expect_error(tr_clear_path_specific_options(""), "prefix")
  expect_error(tr_vector(fgb_url, crs = "EPSG:4326"), "carry their own")

  # Missing wk geometry must still dispatch to the wk bridge, not the scalar string guard
  if (requireNamespace("wk", quietly = TRUE)) {
    v_wk_na <- tr_vector(wk::wkt(NA_character_))
    expect_s3_class(v_wk_na, "terrio_vect")
    expect_identical(dim(v_wk_na)[1L], 1L)
    expect_true(is.na(wk::as_wkb(v_wk_na)))
  }

  # VRT CRS mismatch in core build_vrt_impl redacts remote source URL query when dst_crs is omitted
  utm_file <- file.path(srv_dir, "utm.tif")
  tr_write(
    tr_raster(matrix(1:4, 2, 2), ext = c(xmin = 0, ymin = 0, xmax = 2, ymax = 2), crs = "EPSG:32610"),
    utm_file
  )
  utm_url <- sprintf("%s/utm.tif?token=PLACEHOLDER_UTM_QUERY", base_url)
  wgs_url <- paste0(cog_url, "?token=PLACEHOLDER_WGS_QUERY")
  mos_err <- tryCatch(
    {
      tr_mosaic(c(utm_url, wgs_url), dst = tempfile(fileext = ".vrt"))
      ""
    },
    error = conditionMessage
  )
  expect_match(mos_err, "another CRS")
  expect_false(grepl("PLACEHOLDER_UTM_QUERY", mos_err, fixed = TRUE))
  expect_false(grepl("PLACEHOLDER_WGS_QUERY", mos_err, fixed = TRUE))

  # Signed URL query redaction in stats and readRDS() reopen error diagnostics
  r_signed <- tr_raster(paste0(cog_url, "?sig=SECRET_TOKEN_XYZ"), lazy = TRUE)
  expect_false(any(grepl("SECRET_TOKEN_XYZ", names(tr_network_stats()$files), fixed = TRUE)))
  rds_signed <- tempfile(fileext = ".rds")
  on.exit(unlink(rds_signed), add = TRUE)
  saveRDS(r_signed, rds_signed)
  unlink(cog_file)
  tr_clear_http_cache()
  r_dead <- readRDS(rds_signed)
  err_msg <- tryCatch({ dim(r_dead); "" }, error = conditionMessage)
  expect_match(err_msg, "\\?<redacted>")
  expect_false(grepl("SECRET_TOKEN_XYZ", err_msg, fixed = TRUE))
  redacted_frag <- terrio:::.redact_url_query("https://example.com/a.tif#sig=SECRET_FRAG_XYZ")
  expect_identical(redacted_frag, "https://example.com/a.tif#<redacted>")
  redacted_auth <- terrio:::.redact_url_query("https://user:SECRET_PASS_XYZ@example.com/a.tif?sig=SECRET_QUERY_XYZ")
  expect_identical(redacted_auth, "https://example.com/a.tif?<redacted>")
  redacted_userinfo <- terrio:::.redact_url_query("https://alice:SECRET_PASS_XYZ@example.com/a.tif")
  expect_identical(redacted_userinfo, "https://example.com/a.tif")
  expect_identical(terrio:::.redact_url_query("/tmp/what?design.tif"), "/tmp/what?design.tif")
})
