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
})

test_that("tr_mosaic_multidim() writes .nc and .zarr dst with overwrite and saveRDS support", {
  s1 <- .make_mdim_tile(matrix(c(1, 2, 3, 4), 2, 2, byrow = TRUE), x_coords = c(0, 1), y_coords = c(10, 11))
  s2 <- .make_mdim_tile(matrix(c(5, 6, 7, 8), 2, 2, byrow = TRUE), x_coords = c(2, 3), y_coords = c(10, 11))

  out_nc <- tempfile(fileext = ".nc")
  out_zarr <- tempfile(fileext = ".zarr")
  rds <- tempfile(fileext = ".rds")
  on.exit({
    unlink(c(out_nc, rds))
    unlink(out_zarr, recursive = TRUE)
  }, add = TRUE)

  m_nc <- tr_mosaic_multidim(list(s1, s2), dst = out_nc)
  expect_true(file.exists(out_nc))
  expect_equal(unname(as.array(m_nc[["/temp"]])), unname(as.array(tr_multidim(out_nc)[["/temp"]])))
  saveRDS(m_nc, rds)
  expect_equal(unname(as.array(readRDS(rds)[["/temp"]])), unname(as.array(m_nc[["/temp"]])))

  m_z <- tr_mosaic_multidim(list(s1), dst = out_zarr)
  expect_true(dir.exists(out_zarr))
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

test_that("tr_mosaic_multidim() validates preflight dst, tilde paths, and single-input wrapping", {
  s1 <- .make_mdim_tile(matrix(c(1, 2, 3, 4), 2, 2, byrow = TRUE), x_coords = c(0, 1), y_coords = c(10, 11))
  ds1 <- tr_multidim(s1)

  expect_error(tr_mosaic_multidim(ds1), "wrap a single input in `list\\(\\)`")
  expect_error(tr_mosaic_multidim(ds1[["/temp"]]), "wrap a single input in `list\\(\\)`")
  expect_error(tr_mosaic_multidim(list(ds1[["/temp"]])), "terrio_mdim_array")
  expect_error(tr_mosaic_multidim(s1), "wrap a single input in `list\\(\\)`")
  expect_error(tr_mosaic_multidim("single.nc"), "wrap a single input in `list\\(\\)`")
  expect_error(tr_mosaic_multidim(raw(4)), "wrap a single input in `list\\(\\)`")
  expect_error(tr_mosaic_multidim(list()), "at least one")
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
