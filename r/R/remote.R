# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

.tr_is_url <- function(x) {
  is.character(x) && length(x) == 1L && !is.na(x) &&
    grepl("^(https?://|/vsicurl/)", trimws(x), ignore.case = TRUE)
}

.tr_clean_url <- function(x) {
  sub("^/vsicurl/", "", trimws(x), ignore.case = TRUE)
}

.tr_default_head_length <- function(url, headers = NULL) {
  if (!requireNamespace("curl", quietly = TRUE)) {
    stop(
      "Package 'curl' is required for HTTP Range streaming of remote URLs. ",
      "Install it with install.packages('curl') or supply a custom `fetch_fn`.",
      call. = FALSE
    )
  }

  # 1. Try HTTP HEAD first (transfers 0 body bytes)
  h_head <- curl::new_handle(nobody = TRUE, followlocation = TRUE)
  if (length(headers)) {
    curl::handle_setheaders(h_head, .list = as.list(headers))
  }
  res_head <- tryCatch(curl::curl_fetch_memory(url, handle = h_head), error = function(e) NULL)
  if (!is.null(res_head) && res_head$status_code >= 200L && res_head$status_code < 300L) {
    hdr_h <- curl::parse_headers(res_head$headers)
    cl <- grep("^content-length:", hdr_h, ignore.case = TRUE, value = TRUE)
    if (length(cl)) {
      val <- as.numeric(trimws(sub("^content-length:", "", cl[length(cl)], ignore.case = TRUE)))
      if (is.finite(val) && val > 0) {
        return(val)
      }
    }
  }

  # 2. Streamed 1-byte Range probe (works on S3/GCS presigned GET URLs where HEAD is 403;
  # closes socket immediately after reading 1 byte so non-Range servers never download full GBs!)
  h_rng <- curl::new_handle(followlocation = TRUE)
  curl::handle_setheaders(h_rng, .list = as.list(c("Range" = "bytes=0-0", headers)))
  con <- curl::curl(url, handle = h_rng)
  open(con, "rb")
  on.exit(try(close(con), silent = TRUE), add = TRUE)
  let_one <- readBin(con, "raw", n = 1L)
  info <- curl::handle_data(h_rng)
  hdr_lines <- curl::parse_headers(info$headers)

  if (info$status_code == 206L) {
    cr <- grep("^content-range:", hdr_lines, ignore.case = TRUE, value = TRUE)
    if (length(cr)) {
      m <- regmatches(cr[1L], regexpr("/[0-9]+", cr[1L]))
      if (length(m) && nzchar(m)) {
        return(as.numeric(sub("^/", "", m)))
      }
    }
  }
  if (info$status_code == 200L && length(let_one) > 0L) {
    cl2 <- grep("^content-length:", hdr_lines, ignore.case = TRUE, value = TRUE)
    if (length(cl2)) {
      val2 <- as.numeric(trimws(sub("^content-length:", "", cl2[length(cl2)], ignore.case = TRUE)))
      if (is.finite(val2) && val2 > 0) {
        return(val2)
      }
    }
  }
  stop(
    sprintf("Could not determine byte length of remote resource '%s' (HTTP %d)", url, info$status_code),
    call. = FALSE
  )
}

.tr_default_fetch_range <- function(url, offset, length, headers = NULL) {
  if (!requireNamespace("curl", quietly = TRUE)) {
    stop("Package 'curl' is required for HTTP Range streaming.", call. = FALSE)
  }
  start_str <- format(floor(offset), scientific = FALSE, trim = TRUE)
  end_str <- format(floor(offset + length - 1), scientific = FALSE, trim = TRUE)
  range_hdr <- sprintf("bytes=%s-%s", start_str, end_str)

  h <- curl::new_handle(followlocation = TRUE, maxfilesize = 67108864)
  req_headers <- c("Range" = range_hdr, headers)
  curl::handle_setheaders(h, .list = as.list(req_headers))
  res <- curl::curl_fetch_memory(url, handle = h)

  if (res$status_code == 206L) {
    return(res$content)
  }
  if (res$status_code == 200L) {
    # Server ignored Range and sent full body (only allowed for <= 64 MiB resources via maxfilesize)
    total <- as.double(length(res$content))
    s1 <- floor(offset) + 1.0
    if (s1 > total) return(raw(0))
    s2 <- min(total, floor(offset + length))
    return(res$content[seq.int(s1, s2)])
  }
  stop(
    sprintf("HTTP Range request (%s) to '%s' failed with status %d", range_hdr, url, res$status_code),
    call. = FALSE
  )
}

# Drive a zero-TLS `TrSparse` state machine until `op_fn()` succeeds without missing ranges.
.tr_sparse_drive <- function(sparse, fetch_fn, op_fn, max_rounds = 24L) {
  last_err <- NULL
  for (round in seq_len(max_rounds)) {
    res <- tryCatch(
      list(ok = TRUE, val = op_fn()),
      error = function(e) list(ok = FALSE, err = e)
    )
    if (isTRUE(res$ok)) {
      return(res$val)
    }
    last_err <- res$err
    missing <- sparse$missing_ranges()
    n_req <- length(missing$offset)
    if (n_req == 0L) {
      stop(conditionMessage(last_err), call. = FALSE)
    }
    for (i in seq_len(n_req)) {
      off <- missing$offset[i]
      len <- missing$length[i]
      chunk <- fetch_fn(off, len)
      if (!is.raw(chunk)) {
        stop("`fetch_fn(offset, length)` must return a `raw` byte vector", call. = FALSE)
      }
      sparse$insert(off, chunk)
    }
  }
  stop(
    sprintf(
      "Remote SparseFile streaming did not converge within %d rounds (last error: %s)",
      max_rounds,
      if (!is.null(last_err)) conditionMessage(last_err) else "unknown"
    ),
    call. = FALSE
  )
}

# Drive a zero-TLS `TrSparseObjects` object-store state machine for remote Zarr v2/v3 stores.
.tr_sparse_objects_drive <- function(objs, fetch_obj_fn, op_fn, max_rounds = 32L) {
  last_err <- NULL
  for (round in seq_len(max_rounds)) {
    res <- tryCatch(
      list(ok = TRUE, val = op_fn()),
      error = function(e) list(ok = FALSE, err = e)
    )
    if (isTRUE(res$ok)) {
      return(res$val)
    }
    last_err <- res$err
    reqs <- objs$missing_requests()
    n_req <- length(reqs$key)
    if (n_req == 0L) {
      stop(conditionMessage(last_err), call. = FALSE)
    }
    for (i in seq_len(n_req)) {
      k <- reqs$key[i]
      kind <- reqs$kind[i]
      off <- reqs$offset[i]
      len <- reqs$length[i]
      payload <- fetch_obj_fn(k, kind, off, len)
      if (is.null(payload)) {
        objs$insert_missing(k, kind, off, len)
      } else if (is.raw(payload)) {
        objs$insert(k, kind, off, len, payload)
      } else {
        stop("`fetch_obj_fn(key, kind, offset, length)` must return a `raw` vector or `NULL` (404).", call. = FALSE)
      }
    }
  }
  stop(
    sprintf(
      "Remote Zarr SparseObjects streaming did not converge within %d rounds (last error: %s)",
      max_rounds,
      if (!is.null(last_err)) conditionMessage(last_err) else "unknown"
    ),
    call. = FALSE
  )
}

.tr_default_fetch_zarr_object <- function(base_url, key, kind, offset, length, headers = NULL) {
  if (!requireNamespace("curl", quietly = TRUE)) {
    stop("Package 'curl' is required for remote HTTP Zarr streaming.", call. = FALSE)
  }
  base_clean <- sub("/+$", "", base_url)
  key_clean <- sub("^/+", "", key)
  full_url <- if (nzchar(key_clean)) paste0(base_clean, "/", key_clean) else base_clean

  h <- curl::new_handle(followlocation = TRUE)
  req_hdrs <- headers
  if (identical(kind, "at")) {
    s_str <- format(floor(offset), scientific = FALSE, trim = TRUE)
    e_str <- format(floor(offset + length - 1), scientific = FALSE, trim = TRUE)
    req_hdrs <- c("Range" = sprintf("bytes=%s-%s", s_str, e_str), req_hdrs)
  } else if (identical(kind, "suffix")) {
    l_str <- format(floor(length), scientific = FALSE, trim = TRUE)
    req_hdrs <- c("Range" = sprintf("bytes=-%s", l_str), req_hdrs)
  }
  if (length(req_hdrs)) {
    curl::handle_setheaders(h, .list = as.list(req_hdrs))
  }
  res <- curl::curl_fetch_memory(full_url, handle = h)
  if (res$status_code %in% c(404L, 410L)) {
    return(NULL)
  }
  if (res$status_code %in% c(200L, 206L)) {
    if (res$status_code == 200L) {
      total <- as.double(length(res$content))
      if (identical(kind, "at")) {
        s1 <- floor(offset) + 1.0
        if (s1 > total || floor(length) <= 0.0) return(raw(0))
        s2 <- min(total, floor(offset + length))
        return(res$content[seq.int(s1, s2)])
      }
      if (identical(kind, "suffix")) {
        n_take <- min(total, floor(length))
        if (n_take <= 0.0 || total == 0.0) return(raw(0))
        return(res$content[seq.int(total - n_take + 1.0, total)])
      }
    }
    return(res$content)
  }
  stop(sprintf("HTTP %d fetching Zarr object '%s'", res$status_code, full_url), call. = FALSE)
}
