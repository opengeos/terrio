# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

.make_zarr_v2_store <- function(arrays_spec) {
  store <- list(
    ".zgroup" = charToRaw('{"zarr_format":2}'),
    ".zattrs" = charToRaw("{}")
  )
  for (nm in names(arrays_spec)) {
    sp <- arrays_spec[[nm]]
    shp <- as.integer(sp$shape)
    chk <- if (length(shp)) shp else integer(0)
    zarr_meta <- sprintf(
      '{"zarr_format":2,"shape":[%s],"chunks":[%s],"dtype":"%s","compressor":null,"fill_value":null,"order":"C","filters":null}',
      paste(shp, collapse = ","),
      paste(chk, collapse = ","),
      sp$dtype
    )
    store[[paste0(nm, "/.zarray")]] <- charToRaw(zarr_meta)
    dims_json <- if (length(sp$dims)) {
      paste0('"', sp$dims, '"', collapse = ",")
    } else {
      ""
    }
    store[[paste0(nm, "/.zattrs")]] <- charToRaw(sprintf('{"_ARRAY_DIMENSIONS":[%s]}', dims_json))
    chunk_key <- if (length(shp)) paste(rep("0", length(shp)), collapse = ".") else "0"
    store[[paste0(nm, "/", chunk_key)]] <- sp$bytes
  }
  store
}

.encode_f64_le <- function(x) {
  con <- rawConnection(raw(0), "wb")
  on.exit(close(con), add = TRUE)
  writeBin(as.double(x), con, size = 8L, endian = "little")
  rawConnectionValue(con)
}

.encode_f32_le <- function(x) {
  con <- rawConnection(raw(0), "wb")
  on.exit(close(con), add = TRUE)
  writeBin(as.double(x), con, size = 4L, endian = "little")
  rawConnectionValue(con)
}

.encode_int_le <- function(x, size) {
  con <- rawConnection(raw(0), "wb")
  on.exit(close(con), add = TRUE)
  writeBin(as.integer(x), con, size = size, endian = "little")
  rawConnectionValue(con)
}

.encode_u32_le <- function(x) {
  raw_out <- raw(length(x) * 4L)
  for (i in seq_along(x)) {
    v <- as.numeric(x[i])
    b <- integer(4L)
    for (j in 1:4) {
      b[j] <- as.integer(v %% 256)
      v <- floor(v / 256)
    }
    raw_out[(i - 1L) * 4L + (1:4)] <- as.raw(b)
  }
  raw_out
}

.encode_u64_le <- function(hi_u32, lo_u32) {
  raw_out <- raw(length(hi_u32) * 8L)
  for (i in seq_along(hi_u32)) {
    lo <- .encode_u32_le(lo_u32[i])
    hi <- .encode_u32_le(hi_u32[i])
    raw_out[(i - 1L) * 8L + (1:8)] <- c(lo, hi)
  }
  raw_out
}

test_that("tr_multidim() preserves C-order to R array mapping, lazy slicing, and transposition", {
  # Asymmetric 3 x 2 x 4 (time, y, x) array stored in C-order: aperm(..., 3:1) flattens C-order in R
  expected <- array(seq_len(24L), dim = c(3L, 2L, 4L))
  c_order_vals <- as.integer(aperm(expected, c(3L, 2L, 1L)))
  store <- .make_zarr_v2_store(list(
    cube = list(shape = c(3L, 2L, 4L), dtype = "<i4", dims = c("time", "y", "x"), bytes = .encode_int_le(c_order_vals, 4L)),
    time = list(shape = 3L, dtype = "<i4", dims = "time", bytes = .encode_int_le(c(0L, 6L, 12L), 4L)),
    y = list(shape = 2L, dtype = "<i4", dims = "y", bytes = .encode_int_le(0:1, 4L)),
    x = list(shape = 4L, dtype = "<i4", dims = "x", bytes = .encode_int_le(0:3, 4L))
  ))

  ds <- tr_multidim(store)
  expect_s3_class(ds, "terrio_mdim")
  expect_true("/cube" %in% tr_arrays(ds))
  expect_identical(names(ds), tr_arrays(ds))
  expect_identical(tr_groups(ds), "/")
  expect_match(paste(capture.output(print(ds)), collapse = "\n"), "Driver: Zarr")
  expect_match(paste(capture.output(print(ds)), collapse = "\n"), "Array /cube: Int32 \\[3, 2, 4\\]")

  a <- ds[["/cube"]]
  expect_s3_class(a, "terrio_mdim_array")
  expect_identical(tr_multidim(store, array = "cube") |> dim(), c(3L, 2L, 4L))
  expect_identical(dim(a), c(3L, 2L, 4L))
  expect_identical(names(a), c("time", "y", "x"))
  expect_match(paste(capture.output(print(a)), collapse = "\n"), "<terrio_mdim_array> /cube \\[Int32\\]")

  arr_r <- as.array(a)
  expect_identical(unname(arr_r), expected)
  expect_identical(names(dimnames(arr_r)), c("time", "y", "x"))
  expect_error(tr_read(a), "unscale = FALSE")
  expect_error(tr_read(a, unscale = TRUE), "unscale = FALSE")
  expect_identical(tr_read(a, unscale = FALSE), arr_r)

  # Chained 1-based indexing, slicing, and transpose (name, path, axis)
  v1 <- tr_isel(a, "time", 2L)
  expect_identical(dim(v1), c(2L, 4L))
  expect_identical(names(v1), c("y", "x"))
  expect_identical(unname(as.array(v1)), expected[2L, , ])

  v2 <- tr_slice(v1, "x", start = 2L, count = 2L, step = 2L)
  expect_identical(dim(v2), c(2L, 2L))
  expect_identical(unname(as.array(v2)), expected[2L, , c(2L, 4L)])

  v3 <- aperm(v2, c("x", "y"))
  expect_identical(dim(v3), c(2L, 2L))
  expect_identical(names(v3), c("x", "y"))
  expect_identical(unname(as.array(v3)), t(expected[2L, , c(2L, 4L)]))

  v_rev <- aperm(a)
  expect_identical(dim(v_rev), c(4L, 2L, 3L))
  expect_identical(names(v_rev), c("x", "y", "time"))
  expect_identical(unname(as.array(v_rev)), aperm(expected, c(3L, 2L, 1L)))

  v_path <- aperm(a, c("/x", "/y", "/time"))
  expect_identical(dim(v_path), c(4L, 2L, 3L))
  expect_identical(unname(as.array(v_path)), aperm(expected, c(3L, 2L, 1L)))
  v_idx <- aperm(a, c(3L, 1L, 2L))
  expect_identical(dim(v_idx), c(4L, 3L, 2L))
  expect_identical(unname(as.array(v_idx)), aperm(expected, c(3L, 1L, 2L)))

  # Zero-length slice at end of axis
  v_empty <- tr_slice(a, 3L, start = 5L, count = 0L)
  expect_identical(dim(v_empty), c(3L, 2L, 0L))
  expect_identical(length(as.array(v_empty)), 0L)

  # View survives after dropping dataset handle
  rm(ds, a)
  gc()
  expect_identical(unname(as.array(v3)), t(expected[2L, , c(2L, 4L)]))
})

test_that("tr_multidim() handles 0-D scalars, 1-D arrays, all numeric dtypes, Inf/NaN, and exact int64 round-trips", {
  # i64 value = 2^53 + 7 = 9007199254740999 -> hi_u32 = 2097152 (0x00200000), lo_u32 = 7
  store <- .make_zarr_v2_store(list(
    scalar = list(shape = integer(0), dtype = "<f8", dims = character(0), bytes = .encode_f64_le(42.5)),
    vec1d = list(shape = 3L, dtype = "|u1", dims = "n", bytes = as.raw(c(1L, 200L, 255L))),
    i8_arr = list(shape = 2L, dtype = "|i1", dims = "k2", bytes = .encode_int_le(c(-128L, 127L), 1L)),
    u16_arr = list(shape = 2L, dtype = "<u2", dims = "k2", bytes = .encode_int_le(c(0L, 65535L), 2L)),
    i16_arr = list(shape = 2L, dtype = "<i2", dims = "k2", bytes = .encode_int_le(c(-32768L, 32767L), 2L)),
    u32_arr = list(shape = 2L, dtype = "<u4", dims = "k2", bytes = .encode_u32_le(c(0, 4294967295))),
    i32_ok = list(shape = 2L, dtype = "<i4", dims = "k2", bytes = .encode_int_le(c(-10L, 10L), 4L)),
    i32_min = list(shape = 2L, dtype = "<i4", dims = "k2", bytes = as.raw(c(0x00, 0x00, 0x00, 0x80, 0x01, 0x00, 0x00, 0x00))),
    u64_exact = list(shape = 2L, dtype = "<u8", dims = "k2", bytes = .encode_u64_le(c(0, 2097152), c(5, 0))),
    u64_big = list(shape = 1L, dtype = "<u8", dims = "k1", bytes = .encode_u64_le(2097152, 7)),
    i64_exact = list(shape = 2L, dtype = "<i8", dims = "k2", bytes = .encode_u64_le(c(0, 2097152), c(9, 0))),
    i64_big = list(shape = 1L, dtype = "<i8", dims = "k1", bytes = .encode_u64_le(2097152, 7)),
    f32_arr = list(shape = 4L, dtype = "<f4", dims = "k4", bytes = .encode_f32_le(c(1.5, NaN, Inf, -Inf))),
    f64_arr = list(shape = 4L, dtype = "<f8", dims = "k4", bytes = .encode_f64_le(c(2.5, NaN, Inf, -Inf)))
  ))

  ds <- tr_multidim(store)
  expect_equal(as.array(ds[["scalar"]]), 42.5)
  expect_identical(dim(ds[["scalar"]]), integer(0))
  expect_identical(dim(aperm(ds[["scalar"]])), integer(0))
  expect_equal(as.array(aperm(ds[["scalar"]])), 42.5)
  expect_error(tr_isel(ds[["scalar"]], 1L, 1L), "0-dimensional")

  expect_identical(as.integer(as.array(ds[["vec1d"]])), c(1L, 200L, 255L))
  expect_identical(as.integer(as.array(ds[["i8_arr"]])), c(-128L, 127L))
  expect_identical(as.integer(as.array(ds[["u16_arr"]])), c(0L, 65535L))
  expect_identical(as.integer(as.array(ds[["i16_arr"]])), c(-32768L, 32767L))
  expect_equal(as.numeric(as.array(ds[["u32_arr"]])), c(0, 4294967295))

  v_i32_ok <- as.array(ds[["i32_ok"]])
  expect_type(v_i32_ok, "integer")
  expect_identical(as.integer(v_i32_ok), c(-10L, 10L))

  # Int32::MIN (-2147483648) is promoted to double so it is NOT turned into NA_integer_
  v_i32_min <- as.array(ds[["i32_min"]])
  expect_type(v_i32_min, "double")
  expect_false(anyNA(v_i32_min))
  expect_equal(as.numeric(v_i32_min), c(-2147483648, 1))

  expect_no_warning(v_u64_ex <- as.array(ds[["u64_exact"]]))
  expect_equal(as.numeric(v_u64_ex), c(5, 2^53))
  expect_warning(as.array(ds[["u64_big"]]), "2\\^53")

  expect_no_warning(v_i64_ex <- as.array(ds[["i64_exact"]]))
  expect_equal(as.numeric(v_i64_ex), c(9, 2^53))
  expect_warning(as.array(ds[["i64_big"]]), "2\\^53")

  f32 <- as.numeric(as.array(ds[["f32_arr"]]))
  expect_identical(f32[1L], 1.5)
  expect_true(is.nan(f32[2L]))
  expect_identical(f32[3:4], c(Inf, -Inf))

  f64 <- as.numeric(as.array(ds[["f64_arr"]]))
  expect_identical(f64[1L], 2.5)
  expect_true(is.nan(f64[2L]))
  expect_identical(f64[3:4], c(Inf, -Inf))

  # Exact int64 bytes survive tr_to_bytes() -> tr_multidim() and tr_to_zarr_store() -> tr_multidim()
  nc_bytes <- tr_to_bytes(ds)
  expect_true(is.raw(nc_bytes))
  ds_nc <- tr_multidim(nc_bytes)
  z_out <- tr_to_zarr_store(ds_nc)
  expect_true(is.list(z_out))
  expect_identical(z_out[["i64_big/0"]], store[["i64_big/0"]])
  expect_identical(z_out[["u64_big/0"]], store[["u64_big/0"]])
})

test_that("tr_write(), saveRDS()/readRDS(), tr_info(), and validation guards work for multidim", {
  expected <- array(seq_len(12L), dim = c(3L, 4L))
  store <- .make_zarr_v2_store(list(
    temp = list(shape = c(3L, 4L), dtype = "<i4", dims = c("y", "x"), bytes = .encode_int_le(as.integer(t(expected)), 4L))
  ))
  store[["text/.zarray"]] <- charToRaw('{"zarr_format":2,"shape":[2],"chunks":[2],"dtype":"|S3","compressor":null,"fill_value":null,"order":"C","filters":null}')
  store[["text/.zattrs"]] <- charToRaw("{}")
  store[["text/0"]] <- charToRaw("onetwo")

  ds_unsup <- tr_multidim(store)
  expect_identical(tr_arrays(ds_unsup), "/temp")
  inf_raw <- tr_info(ds_unsup)
  expect_true(is.list(inf_raw))
  if (requireNamespace("jsonlite", quietly = TRUE)) {
    expect_identical(inf_raw$root$unsupported_arrays$path, "/text")
    inf_arr <- tr_info(ds_unsup[["/temp"]])
    expect_identical(inf_arr$path, "/temp")
    view_info <- tr_info(aperm(tr_slice(ds_unsup[["/temp"]], "x", 2L, 2L), c("x", "y")))
    expect_identical(view_info$path, "/temp")
    expect_identical(view_info$chunks, c(3L, 4L))
    expect_identical(view_info$dimensions$name, c("x", "y"))
    expect_identical(view_info$dimensions$size, c(2L, 3L))
  }

  # Clean numeric store for write round-trips
  clean_store <- .make_zarr_v2_store(list(
    temp = list(shape = c(3L, 4L), dtype = "<i4", dims = c("y", "x"), bytes = .encode_int_le(as.integer(t(expected)), 4L))
  ))
  ds <- tr_multidim(clean_store)

  nc_path <- tempfile(fileext = ".nc")
  z_path <- tempfile(fileext = ".zarr")
  on.exit(unlink(c(nc_path, z_path), recursive = TRUE), add = TRUE)

  tr_write(ds, nc_path)
  expect_error(tr_write(ds, nc_path), "overwrite = FALSE")
  tr_write(ds, nc_path, overwrite = TRUE)
  tr_write(ds, z_path)
  tr_write(ds, z_path, overwrite = TRUE)
  expect_error(tr_write(ds[["/temp"]], nc_path), "terrio_mdim")

  ds_file <- tr_multidim(nc_path)
  expect_identical(unname(as.array(ds_file[["/temp"]])), expected)

  # Leading-space filename is preserved verbatim (not trimmed)
  sp_dir <- tempfile("terrio_space_")
  dir.create(sp_dir)
  on.exit(unlink(sp_dir, recursive = TRUE), add = TRUE)
  sp_nc <- file.path(sp_dir, " leading_space.nc")
  tr_write(ds, sp_nc)
  expect_identical(unname(as.array(tr_multidim(sp_nc)[["/temp"]])), expected)

  # Overwriting an open local Zarr store invalidates stale views on that store
  expected2 <- array(seq_len(12L) + 100L, dim = c(3L, 4L))
  ds2 <- tr_multidim(.make_zarr_v2_store(list(
    temp = list(shape = c(3L, 4L), dtype = "<i4", dims = c("y", "x"), bytes = .encode_int_le(as.integer(t(expected2)), 4L))
  )))
  ds_z_open <- tr_multidim(z_path)
  v_z_open <- ds_z_open[["/temp"]]
  ds_z_gdal <- tr_multidim(sprintf('ZARR:"%s"', z_path))
  v_z_gdal <- ds_z_gdal[["/temp"]]
  ds_z_unquoted <- tr_multidim(sprintf("ZARR:%s:/temp", z_path))
  v_z_unquoted <- ds_z_unquoted[["/array"]]
  expect_identical(unname(as.array(v_z_unquoted)), expected)
  tr_write(ds2, z_path, overwrite = TRUE)
  expect_error(as.array(v_z_open), "reopen")
  expect_error(as.array(v_z_gdal), "reopen")
  expect_error(as.array(v_z_unquoted), "reopen")
  expect_identical(unname(as.array(tr_multidim(z_path)[["/temp"]])), expected2)

  # saveRDS / readRDS rehydration on file, raw bytes, zarr_store, and chained view
  raw_nc <- tr_to_bytes(ds)
  ds_raw <- tr_multidim(raw_nc)
  view_chained <- aperm(tr_slice(tr_isel(ds_file[["/temp"]], "y", 2L), "x", 2L, 3L))

  rds_files <- tempfile(fileext = ".rds")
  rds_raw <- tempfile(fileext = ".rds")
  rds_zarr <- tempfile(fileext = ".rds")
  rds_view <- tempfile(fileext = ".rds")
  on.exit(unlink(c(rds_files, rds_raw, rds_zarr, rds_view)), add = TRUE)

  saveRDS(ds_file, rds_files)
  saveRDS(ds_raw, rds_raw)
  saveRDS(ds, rds_zarr)
  saveRDS(view_chained, rds_view)

  expect_identical(unname(as.array(readRDS(rds_files)[["/temp"]])), expected)
  expect_identical(unname(as.array(readRDS(rds_raw)[["/temp"]])), expected)
  expect_identical(unname(as.array(readRDS(rds_zarr)[["/temp"]])), expected)
  expect_identical(unname(as.array(readRDS(rds_view))), array(expected[2L, 2:4], dim = 3L))

  # Relative unquoted Zarr selector stays anchored across working-directory changes after readRDS()
  old_wd <- getwd()
  on.exit(setwd(old_wd), add = TRUE)
  rel_dir1 <- tempfile("terrio_rel_z1_")
  rel_dir2 <- tempfile("terrio_rel_z2_")
  dir.create(rel_dir1)
  dir.create(rel_dir2)
  on.exit(unlink(c(rel_dir1, rel_dir2), recursive = TRUE), add = TRUE)
  tr_write(ds, file.path(rel_dir1, "rel.zarr"))
  tr_write(ds2, file.path(rel_dir2, "rel.zarr"))
  rds_rel_zarr <- tempfile(fileext = ".rds")
  on.exit(unlink(rds_rel_zarr), add = TRUE)
  setwd(rel_dir1)
  v_rel_zarr <- tr_multidim("ZARR:rel.zarr:/temp")[["/array"]]
  saveRDS(v_rel_zarr, rds_rel_zarr)
  setwd(rel_dir2)
  expect_identical(unname(as.array(readRDS(rds_rel_zarr))), expected)
  setwd(old_wd)

  # Input validation guards
  a <- ds[["/temp"]]
  expect_error(tr_multidim(list(charToRaw("abc"))), "named")
  expect_error(tr_multidim(list(a = 1L)), "raw")
  expect_error(tr_multidim(clean_store, array = c("a", "b")), "single non-empty")
  expect_error(tr_isel(a, 1L, 0L), ">= 1")
  expect_error(tr_isel(a, 1L, 1.5), ">= 1")
  expect_error(tr_isel(a, 1L, NA_integer_), ">= 1")
  expect_error(tr_isel(a, TRUE, 1L), "dimension")
  expect_error(tr_isel(a, 9L, 1L), "out of range")
  expect_error(tr_slice(a, 1L, 0L, 1L), ">= 1")
  expect_error(tr_slice(a, 1L, 1L, -1L), ">= 0")
  expect_error(tr_slice(a, 1L, 1L, 1L, step = 0L), ">= 1")
  expect_error(aperm(a, resize = FALSE), "resize = FALSE")
  expect_error(aperm(a, foo = TRUE), "Unused argument")
  expect_error(aperm(a, c("missing", "x")), "unknown dimension")
  expect_error(tr_to_bytes(ds, driver = "Zarr"), "tr_to_zarr_store")
  expect_error(tr_to_bytes(ds, filename = "bad.zarr"), "tr_to_zarr_store")
  expect_error(tr_to_bytes(ds, compress = "DEFLATE"), "not supported")
})
