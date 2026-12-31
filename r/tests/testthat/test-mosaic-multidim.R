# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

.make_mdim_tile <- function(vals, x_coords, y_coords, with_extra = FALSE) {
  encode_f64 <- function(v) {
    con <- rawConnection(raw(0), "wb")
    on.exit(close(con), add = TRUE)
    writeBin(as.double(v), con, size = 8L, endian = "little")
    rawConnectionValue(con)
  }
  ny <- length(y_coords)
  nx <- length(x_coords)
  c_vals <- as.double(t(vals))
  specs <- list(
    temp = list(shape = c(ny, nx), dims = c("y", "x"), bytes = encode_f64(c_vals)),
    y = list(shape = ny, dims = "y", bytes = encode_f64(y_coords)),
    x = list(shape = nx, dims = "x", bytes = encode_f64(x_coords))
  )
  if (with_extra) {
    specs$extra <- list(shape = c(ny, nx), dims = c("y", "x"), bytes = encode_f64(c_vals + 100))
  }
  store <- list(
    ".zgroup" = charToRaw('{"zarr_format":2}'),
    ".zattrs" = charToRaw("{}")
  )
  for (nm in names(specs)) {
    sp <- specs[[nm]]
    shp <- as.integer(sp$shape)
    zarr_meta <- sprintf(
      '{"zarr_format":2,"shape":[%s],"chunks":[%s],"dtype":"<f8","compressor":null,"fill_value":null,"order":"C","filters":null}',
      paste(shp, collapse = ","),
      paste(shp, collapse = ",")
    )
    store[[paste0(nm, "/.zarray")]] <- charToRaw(zarr_meta)
    dims_json <- paste0('"', sp$dims, '"', collapse = ",")
    store[[paste0(nm, "/.zattrs")]] <- charToRaw(sprintf('{"_ARRAY_DIMENSIONS":[%s]}', dims_json))
    chunk_key <- paste(rep("0", length(shp)), collapse = ".")
    store[[paste0(nm, "/", chunk_key)]] <- sp$bytes
  }
  store
}

test_that("tr_mosaic_multidim() mosaics coordinate-aligned tiles with last-wins overlap and lazy slicing", {
  s1 <- .make_mdim_tile(matrix(c(1, 2, 3, 4), 2, 2, byrow = TRUE), x_coords = c(0, 1), y_coords = c(10, 11), with_extra = TRUE)
  s2 <- .make_mdim_tile(matrix(c(20, 30, 40, 50), 2, 2, byrow = TRUE), x_coords = c(1, 2), y_coords = c(10, 11), with_extra = TRUE)

  m <- tr_mosaic_multidim(list(s1, s2))
  expect_s3_class(m, "terrio_mdim")
  expect_true(all(c("/temp", "/extra") %in% tr_arrays(m)))
  expect_identical(dim(m[["/temp"]]), c(2L, 3L))

  expected <- matrix(c(1, 20, 30, 3, 40, 50), 2, 3, byrow = TRUE)
  expect_equal(unname(as.array(m[["/temp"]])), expected, tolerance = 1e-12)
  expect_equal(unname(as.array(tr_slice(m[["/temp"]], "x", 2L, 2L))), expected[, 2:3], tolerance = 1e-12)
  expect_equal(as.numeric(as.array(tr_isel(m[["/temp"]], "y", 2L))), expected[2L, ], tolerance = 1e-12)

  # Subset arrays
  m_sub <- tr_mosaic_multidim(list(tr_multidim(s1), tr_multidim(s2)), arrays = "temp")
  expect_true("/temp" %in% tr_arrays(m_sub))
  expect_false("/extra" %in% tr_arrays(m_sub))

  # Named list of raw NetCDF buffers must NOT be confused with a single Zarr store list,
  # even if an outer list label collides with a Zarr metadata filename such as `.zgroup`.
  nc_raw1 <- tr_to_bytes(tr_multidim(s1))
  nc_raw2 <- tr_to_bytes(tr_multidim(s2))
  m_named_raw <- tr_mosaic_multidim(list(first = nc_raw1, second = nc_raw2))
  expect_equal(unname(as.array(m_named_raw[["/temp"]])), expected, tolerance = 1e-12)
  m_collision_raw <- tr_mosaic_multidim(list(.zgroup = nc_raw1, second = nc_raw2))
  expect_equal(unname(as.array(m_collision_raw[["/temp"]])), expected, tolerance = 1e-12)

  # Lazy hyperslab fetching: non-intersecting tile chunk is untouched until selected
  s_clean <- .make_mdim_tile(matrix(c(1, 2, 3, 4), 2, 2, byrow = TRUE), x_coords = c(0, 1), y_coords = c(10, 11))
  s_bad_chunk <- .make_mdim_tile(matrix(c(5, 6, 7, 8), 2, 2, byrow = TRUE), x_coords = c(2, 3), y_coords = c(10, 11))
  s_bad_chunk[["temp/0.0"]] <- as.raw(0xFF)
  m_lazy <- tr_mosaic_multidim(list(s_clean, s_bad_chunk))
  expect_equal(
    unname(as.array(tr_slice(m_lazy[["/temp"]], "x", 1L, 2L))),
    matrix(c(1, 2, 3, 4), 2, 2, byrow = TRUE),
    tolerance = 1e-12
  )
  expect_error(as.array(m_lazy[["/temp"]]))
})

test_that("tr_mosaic_multidim() writes .nc and .zarr dst with overwrite and saveRDS support", {
  s1 <- .make_mdim_tile(matrix(c(1, 2, 3, 4), 2, 2, byrow = TRUE), x_coords = c(0, 1), y_coords = c(10, 11))
  s2 <- .make_mdim_tile(matrix(c(5, 6, 7, 8), 2, 2, byrow = TRUE), x_coords = c(2, 3), y_coords = c(10, 11))

  out_nc <- tempfile(fileext = ".nc")
  out_zarr <- tempfile(fileext = ".zarr")
  non_zarr_dir <- paste0(tempfile(), ".zarr")
  rds <- tempfile(fileext = ".rds")
  on.exit({
    unlink(c(out_nc, rds))
    unlink(c(out_zarr, non_zarr_dir), recursive = TRUE)
  }, add = TRUE)

  m_nc_1 <- tr_mosaic_multidim(list(s1), dst = out_nc)
  expect_true(file.exists(out_nc))
  expect_identical(dim(m_nc_1[["/temp"]]), c(2L, 2L))
  expect_error(tr_mosaic_multidim(list(s1, s2), dst = out_nc), "already exists")
  m_nc <- tr_mosaic_multidim(list(s1, s2), dst = out_nc, overwrite = TRUE)
  expect_identical(dim(m_nc[["/temp"]]), c(2L, 4L))
  expect_error(as.array(m_nc_1[["/temp"]]), "changed on disk")
  expect_equal(unname(as.array(m_nc[["/temp"]])), unname(as.array(tr_multidim(out_nc)[["/temp"]])))
  saveRDS(m_nc, rds)
  expect_equal(unname(as.array(readRDS(rds)[["/temp"]])), unname(as.array(m_nc[["/temp"]])))

  # Non-Zarr directories are never deleted even with overwrite = TRUE
  dir.create(non_zarr_dir)
  writeLines("keep", file.path(non_zarr_dir, "keep.txt"))
  expect_error(tr_mosaic_multidim(list(s1), dst = non_zarr_dir, overwrite = TRUE), "non-Zarr")
  expect_identical(readLines(file.path(non_zarr_dir, "keep.txt")), "keep")

  m_z <- tr_mosaic_multidim(list(s1), dst = paste0(out_zarr, "/"))
  expect_true(dir.exists(out_zarr))
  if (.Platform$OS.type == "unix") {
    # On POSIX, `\` is a literal filename character rather than a path separator:
    # `out.zarr\` must be refused at preflight without touching sibling `out.zarr`.
    expect_error(
      tr_mosaic_multidim(c("missing1.nc", "missing2.nc"), dst = paste0(out_zarr, "\\"), overwrite = TRUE),
      "\\.nc.*\\.zarr"
    )
    expect_equal(unname(as.array(tr_multidim(out_zarr)[["/temp"]])), matrix(c(1, 2, 3, 4), 2, 2, byrow = TRUE))
  }
  expect_error(tr_mosaic_multidim(list(s1, s2), dst = out_zarr), "already exists")
  # Overwrite a source Zarr store itself while expanding its domain (2x2 -> 2x4) via staged replacement:
  # returned handle must read from the newly written snapshot, and old handle must be flagged stale.
  s2_zarr <- tempfile(fileext = ".zarr")
  on.exit(unlink(s2_zarr, recursive = TRUE), add = TRUE)
  tr_write(tr_multidim(s2), s2_zarr)
  m_z2 <- tr_mosaic_multidim(list(tr_multidim(out_zarr), tr_multidim(s2_zarr)), dst = out_zarr, overwrite = TRUE)
  expect_identical(dim(m_z2[["/temp"]]), c(2L, 4L))
  expect_equal(unname(as.array(m_z2[["/temp"]])), unname(as.array(m_nc[["/temp"]])))
  expect_error(as.array(m_z[["/temp"]]), "changed on disk")
})

test_that("tr_mosaic_multidim() invalidates lazy mosaics and derived views when local sources change", {
  s1 <- .make_mdim_tile(matrix(c(1, 2, 3, 4), 2, 2, byrow = TRUE), x_coords = c(0, 1), y_coords = c(10, 11))
  s2 <- .make_mdim_tile(matrix(c(5, 6, 7, 8), 2, 2, byrow = TRUE), x_coords = c(2, 3), y_coords = c(10, 11))
  s_rep <- .make_mdim_tile(matrix(c(91, 92, 93, 94), 2, 2, byrow = TRUE), x_coords = c(100, 101), y_coords = c(200, 201))

  z1 <- tempfile(fileext = ".zarr")
  z2 <- tempfile(fileext = ".zarr")
  on.exit(unlink(c(z1, z2), recursive = TRUE), add = TRUE)
  tr_write(tr_multidim(s1), z1)
  tr_write(tr_multidim(s2), z2)

  m1 <- tr_mosaic_multidim(list(z1))
  v1 <- m1[["/temp"]]
  v1_sliced <- tr_slice(v1, "x", 1L, 1L)
  m_nested <- tr_mosaic_multidim(list(m1, z2))
  v_nested <- m_nested[["/temp"]]

  expect_equal(unname(as.array(v1)), matrix(c(1, 2, 3, 4), 2, 2, byrow = TRUE), tolerance = 1e-12)
  expect_identical(dim(v_nested), c(2L, 4L))

  # Replace underlying Zarr store z1 on disk
  tr_write(tr_multidim(s_rep), z1, overwrite = TRUE)

  expect_error(as.array(v1), "changed on disk")
  expect_error(as.array(v1_sliced), "changed on disk")
  expect_error(m1[["/temp"]], "changed on disk")
  expect_error(tr_arrays(m1), "changed on disk")
  expect_error(as.array(v_nested), "changed on disk")
  expect_error(m_nested[["/temp"]], "changed on disk")
  expect_error(tr_mosaic_multidim(list(m1, z2)), "changed on disk")
})

test_that("tr_mosaic_multidim() validates preflight dst, tilde paths, and single-input wrapping", {
  s1 <- .make_mdim_tile(matrix(c(1, 2, 3, 4), 2, 2, byrow = TRUE), x_coords = c(0, 1), y_coords = c(10, 11))
  ds1 <- tr_multidim(s1)

  expect_error(tr_mosaic_multidim(ds1), "wrap a single input in `list\\(\\)`")
  expect_error(tr_mosaic_multidim(ds1[["/temp"]]), "wrap a single input in `list\\(\\)`")
  expect_error(tr_mosaic_multidim(list(ds1[["/temp"]])), "terrio_mdim_array")
  expect_error(tr_mosaic_multidim(s1), "wrap a single input in `list\\(\\)`")
  ws_s1 <- s1
  ws_s1[[".zgroup"]] <- charToRaw(" \n\t{\"zarr_format\": 2}\n ")
  expect_error(tr_mosaic_multidim(ws_s1), "wrap a single input in `list\\(\\)`")
  prefixed_s1 <- stats::setNames(s1, paste0("cube.zarr/", names(s1)))
  expect_error(tr_mosaic_multidim(prefixed_s1), "wrap a single input in `list\\(\\)`")
  expect_error(tr_mosaic_multidim("single.nc"), "wrap a single input in `list\\(\\)`")
  expect_error(tr_mosaic_multidim(raw(4)), "wrap a single input in `list\\(\\)`")
  expect_error(tr_mosaic_multidim(list()), "at least one")
  expect_error(tr_mosaic_multidim(character(0)), "at least one")
  expect_error(tr_mosaic_multidim(list(NULL)), "`x` elements")

  # Preflight dst failures run before opening nonexistent inputs
  expect_error(tr_mosaic_multidim(c("missing1.nc", "missing2.nc"), dst = "https://example.com/out.nc"), "local")
  expect_error(tr_mosaic_multidim(c("missing1.nc", "missing2.nc"), dst = tempfile(fileext = ".tif")), "\\.nc.*\\.zarr")
  existing_nc <- tempfile(fileext = ".nc")
  on.exit(unlink(existing_nc), add = TRUE)
  writeLines("sentinel", existing_nc)
  expect_error(tr_mosaic_multidim(c("missing1.nc", "missing2.nc"), dst = existing_nc), "already exists")
  expect_identical(readLines(existing_nc), "sentinel")

  single_ok <- tr_mosaic_multidim(list(s1))
  expect_identical(dim(single_ok[["/temp"]]), c(2L, 2L))

  if (.Platform$OS.type == "unix") {
    home_parts <- Filter(nzchar, strsplit(normalizePath(path.expand("~"), winslash = "/"), "/")[[1L]])
    up_to_root <- paste(rep("..", length(home_parts)), collapse = "/")
    to_tilde <- function(p) paste0("~/", up_to_root, p)
    t_in <- tempfile(fileext = ".nc")
    t_out <- tempfile(fileext = ".nc")
    on.exit(unlink(c(t_in, t_out)), add = TRUE)
    tr_write(ds1, t_in)
    m_tilde <- tr_mosaic_multidim(list(to_tilde(normalizePath(t_in, winslash = "/"))), dst = to_tilde(t_out))
    expect_true(file.exists(t_out))
    expect_identical(dim(m_tilde[["/temp"]]), c(2L, 2L))
  }
})

test_that("tr_mosaic_multidim() preserves warnings queued while opening sources", {
  s1 <- .make_mdim_tile(matrix(c(1, 2, 3, 4), 2, 2, byrow = TRUE), x_coords = c(0, 1), y_coords = c(10, 11))

  srv_script <- tempfile(fileext = ".R")
  ready_file <- tempfile(fileext = ".ready")
  on.exit(unlink(c(srv_script, ready_file)), add = TRUE)
  writeLines(c(
    'ready_file <- commandArgs(trailingOnly = TRUE)[1L]',
    'srv <- NULL',
    'port <- sample(40000:49000, 1L)',
    'for (p in seq(port, port + 40L)) {',
    '  srv <- tryCatch(serverSocket(p), error = function(e) NULL)',
    '  if (!is.null(srv)) { port <- p; break }',
    '}',
    'if (is.null(srv)) stop("Failed to bind port")',
    'writeLines(as.character(port), ready_file)',
    't0 <- Sys.time()',
    'repeat {',
    '  if (as.numeric(difftime(Sys.time(), t0, units = "secs")) > 30) break',
    '  con <- tryCatch(socketAccept(srv, blocking = TRUE, open = "r+b", timeout = 1), error = function(e) NULL)',
    '  if (is.null(con)) next',
    '  lines <- character()',
    '  repeat {',
    '    ln <- tryCatch(readLines(con, n = 1L, warn = FALSE), error = function(e) character())',
    '    if (!length(ln) || !nzchar(ln)) break',
    '    lines <- c(lines, ln)',
    '  }',
    '  if (!length(lines)) { try(close(con), silent = TRUE); next }',
    '  target <- strsplit(lines[1L], " ", fixed = TRUE)[[1L]][2L]',
    '  if (identical(target, "/__shutdown__")) {',
    '    writeBin(charToRaw("HTTP/1.1 200 OK\\r\\nContent-Length: 0\\r\\nConnection: close\\r\\n\\r\\n"), con)',
    '    try(close(con), silent = TRUE)',
    '    break',
    '  } else if (identical(target, "/bucket/nolist.zarr/.zgroup")) {',
    '    body <- charToRaw("{\\"zarr_format\\":2}")',
    '    hdr <- sprintf("HTTP/1.1 200 OK\\r\\nContent-Length: %d\\r\\nConnection: close\\r\\n\\r\\n", length(body))',
    '    writeBin(c(charToRaw(hdr), body), con)',
    '  } else if (grepl("^/bucket/nolist\\\\.zarr/(\\\\.zattrs|\\\\.zmetadata|zarr\\\\.json|\\\\.zarray)$", target)) {',
    '    writeBin(charToRaw("HTTP/1.1 404 Not Found\\r\\nContent-Length: 0\\r\\nConnection: close\\r\\n\\r\\n"), con)',
    '  } else {',
    '    writeBin(charToRaw("HTTP/1.1 403 Forbidden\\r\\nContent-Length: 0\\r\\nConnection: close\\r\\n\\r\\n"), con)',
    '  }',
    '  try(close(con), silent = TRUE)',
    '}',
    'try(close(srv), silent = TRUE)'
  ), srv_script)

  rbin <- file.path(R.home("bin"), "Rscript")
  system2(rbin, c(shQuote(srv_script), shQuote(ready_file)), wait = FALSE)
  for (i in seq_len(80L)) {
    if (file.exists(ready_file) && length(readLines(ready_file, warn = FALSE)) >= 1L) break
    Sys.sleep(0.05)
  }
  skip_if_not(file.exists(ready_file), "Local test socket server did not start")
  port <- as.integer(readLines(ready_file, warn = FALSE)[1L])
  on.exit({
    con <- tryCatch(socketConnection("127.0.0.1", port = port, open = "r+b", blocking = TRUE, timeout = 1), error = function(e) NULL)
    if (!is.null(con)) {
      try(writeLines(c("GET /__shutdown__ HTTP/1.1", "Host: 127.0.0.1", ""), con), silent = TRUE)
      try(close(con), silent = TRUE)
    }
  }, add = TRUE)

  env_keys <- c(
    "AWS_S3_ENDPOINT",
    "AWS_HTTPS",
    "AWS_VIRTUAL_HOSTING",
    "AWS_NO_SIGN_REQUEST",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY"
  )
  old_env <- Sys.getenv(env_keys, unset = NA_character_)
  on.exit({
    for (nm in env_keys) {
      if (is.na(old_env[[nm]])) {
        Sys.unsetenv(nm)
      } else {
        do.call(Sys.setenv, stats::setNames(list(old_env[[nm]]), nm))
      }
    }
  }, add = TRUE)
  Sys.setenv(
    AWS_S3_ENDPOINT = sprintf("127.0.0.1:%d", port),
    AWS_HTTPS = "NO",
    AWS_VIRTUAL_HOSTING = "FALSE",
    AWS_NO_SIGN_REQUEST = "NO",
    AWS_ACCESS_KEY_ID = "key",
    AWS_SECRET_ACCESS_KEY = "secret"
  )

  tr_clear_http_cache()
  expect_warning(
    m_warn <- tr_mosaic_multidim(list("s3://bucket/nolist.zarr", s1)),
    "listing s3://bucket/nolist.zarr"
  )
  expect_equal(unname(as.array(m_warn[["/temp"]])), matrix(c(1, 2, 3, 4), 2, 2, byrow = TRUE), tolerance = 1e-12)
})
