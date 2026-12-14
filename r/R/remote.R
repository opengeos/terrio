# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

.tr_is_url <- function(x) {
  is.character(x) && length(x) == 1L && !is.na(x) &&
    grepl("^(https?://|/vsicurl/)", trimws(x), ignore.case = TRUE)
}

.tr_clean_url <- function(x) {
  sub("^/vsicurl/", "", trimws(x), ignore.case = TRUE)
}

# Extract normalized `scheme://host[:port]` origin for cross-origin redirect checks.
.tr_url_origin <- function(u) {
  m <- regmatches(u, regexpr("^https?://[^/?#]+", trimws(u), ignore.case = TRUE))
  if (length(m) == 1L && nzchar(m)) tolower(m) else ""
}

# Strip sensitive credential headers when following a cross-origin HTTP redirect.
.tr_strip_cross_origin_auth <- function(headers) {
  if (!length(headers)) return(headers)
  nms <- names(headers)
  if (is.null(nms)) return(headers)
  sensitive <- tolower(trimws(nms)) %in% c(
    "authorization",
    "proxy-authorization",
    "cookie",
    "x-amz-security-token",
    "x-goog-meta-authorization"
  )
  headers[!sensitive]
}

.tr_resolve_redirect_url <- function(current_url, location) {
  loc <- trimws(location)
  if (grepl("^https?://", loc, ignore.case = TRUE)) {
    return(loc)
  }
  if (!grepl("^https?://", loc, ignore.case = TRUE) && grepl("^[a-z][a-z0-9+.-]*:", loc, ignore.case = TRUE)) {
    stop(sprintf("Refusing redirect to non-HTTP(S) scheme: '%s'", loc), call. = FALSE)
  }
  origin <- .tr_url_origin(current_url)
  if (startsWith(loc, "/")) {
    return(paste0(origin, loc))
  }
  base_dir <- sub("/[^/?#]*([?#].*)?$", "/", current_url)
  paste0(base_dir, loc)
}

# Execute `curl_fetch_memory` with HTTP/HTTPS-only redirects (`protocols = 3L`)
# and automatic stripping of custom credential headers across origins.
.tr_curl_fetch_safe <- function(url, req_headers = NULL, nobody = FALSE, maxfilesize = NULL, max_redirs = 5L) {
  cur_url <- url
  cur_headers <- req_headers
  for (hop in seq.int(0L, max_redirs)) {
    opts <- list(
      followlocation = FALSE,
      protocols = 3L,
      redir_protocols = 3L,
      unrestricted_auth = FALSE
    )
    if (isTRUE(nobody)) opts$nobody <- TRUE
    if (!is.null(maxfilesize)) opts$maxfilesize <- maxfilesize
    h <- do.call(curl::new_handle, opts)
    if (length(cur_headers)) {
      curl::handle_setheaders(h, .list = as.list(cur_headers))
    }
    res <- curl::curl_fetch_memory(cur_url, handle = h)
    if (res$status_code %in% c(301L, 302L, 303L, 307L, 308L)) {
      if (hop == max_redirs) {
        stop(sprintf("Maximum HTTP redirects (%d) exceeded for '%s'", max_redirs, url), call. = FALSE)
      }
      hdr_lines <- curl::parse_headers(res$headers)
      loc_line <- grep("^location:", hdr_lines, ignore.case = TRUE, value = TRUE)
      if (!length(loc_line)) return(res)
      loc_val <- sub("^location:\\s*", "", loc_line[length(loc_line)], ignore.case = TRUE)
      next_url <- .tr_resolve_redirect_url(cur_url, loc_val)
      if (!identical(.tr_url_origin(cur_url), .tr_url_origin(next_url))) {
        cur_headers <- .tr_strip_cross_origin_auth(cur_headers)
      }
      cur_url <- next_url
      next
    }
    return(res)
  }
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
  res_head <- tryCatch(.tr_curl_fetch_safe(url, req_headers = headers, nobody = TRUE), error = function(e) NULL)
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
  # follows redirects hop-by-hop stripping cross-origin credentials and closes socket after 1 byte)
  cur_url <- url
  cur_headers <- headers
  for (hop in seq.int(0L, 5L)) {
    h_rng <- curl::new_handle(
      followlocation = FALSE,
      protocols = 3L,
      redir_protocols = 3L,
      unrestricted_auth = FALSE
    )
    curl::handle_setheaders(h_rng, .list = as.list(c("Range" = "bytes=0-0", cur_headers)))
    con <- curl::curl(cur_url, handle = h_rng)
    open(con, "rb")
    let_one <- tryCatch(readBin(con, "raw", n = 1L), finally = try(close(con), silent = TRUE))
    info <- curl::handle_data(h_rng)
    hdr_lines <- curl::parse_headers(info$headers)

    if (info$status_code %in% c(301L, 302L, 303L, 307L, 308L)) {
      if (hop == 5L) {
        stop(sprintf("Maximum HTTP redirects (5) exceeded probing '%s'", url), call. = FALSE)
      }
      loc_line <- grep("^location:", hdr_lines, ignore.case = TRUE, value = TRUE)
      if (!length(loc_line)) break
      loc_val <- sub("^location:\\s*", "", loc_line[length(loc_line)], ignore.case = TRUE)
      next_url <- .tr_resolve_redirect_url(cur_url, loc_val)
      if (!identical(.tr_url_origin(cur_url), .tr_url_origin(next_url))) {
        cur_headers <- .tr_strip_cross_origin_auth(cur_headers)
      }
      cur_url <- next_url
      next
    }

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
  stop(sprintf("Could not determine byte length of remote resource '%s'", url), call. = FALSE)
}

.tr_default_fetch_range <- function(url, offset, length, headers = NULL) {
  if (!requireNamespace("curl", quietly = TRUE)) {
    stop("Package 'curl' is required for HTTP Range streaming.", call. = FALSE)
  }
  if (!is.finite(length) || floor(length) <= 0) {
    return(raw(0))
  }
  start_str <- format(floor(offset), scientific = FALSE, trim = TRUE)
  end_str <- format(floor(offset + length - 1), scientific = FALSE, trim = TRUE)
  range_hdr <- sprintf("bytes=%s-%s", start_str, end_str)

  req_headers <- c("Range" = range_hdr, headers)
  res <- .tr_curl_fetch_safe(url, req_headers = req_headers, maxfilesize = 67108864)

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
  final_res <- tryCatch(
    list(ok = TRUE, val = op_fn()),
    error = function(e) list(ok = FALSE, err = e)
  )
  if (isTRUE(final_res$ok)) {
    return(final_res$val)
  }
  last_err <- final_res$err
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
  final_res <- tryCatch(
    list(ok = TRUE, val = op_fn()),
    error = function(e) list(ok = FALSE, err = e)
  )
  if (isTRUE(final_res$ok)) {
    return(final_res$val)
  }
  last_err <- final_res$err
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
  if (kind %in% c("at", "suffix") && (!is.finite(length) || floor(length) <= 0)) {
    return(raw(0))
  }
  base_clean <- sub("/+$", "", base_url)
  key_clean <- sub("^/+", "", key)
  full_url <- if (nzchar(key_clean)) paste0(base_clean, "/", key_clean) else base_clean

  req_hdrs <- headers
  if (identical(kind, "at")) {
    s_str <- format(floor(offset), scientific = FALSE, trim = TRUE)
    e_str <- format(floor(offset + length - 1), scientific = FALSE, trim = TRUE)
    req_hdrs <- c("Range" = sprintf("bytes=%s-%s", s_str, e_str), req_hdrs)
  } else if (identical(kind, "suffix")) {
    l_str <- format(floor(length), scientific = FALSE, trim = TRUE)
    req_hdrs <- c("Range" = sprintf("bytes=-%s", l_str), req_hdrs)
  }
  res <- .tr_curl_fetch_safe(full_url, req_headers = req_hdrs)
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
