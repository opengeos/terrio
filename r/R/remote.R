# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

.redact_url_query <- function(path) {
  if (!is.character(path) || length(path) != 1L || is.na(path)) {
    return(path)
  }
  if (!grepl("://", path, fixed = TRUE) && !grepl("^/vsi[a-z0-9_]+/", path)) {
    return(path)
  }
  path <- gsub("(://)[^/?#]*@", "\\1", path)
  sub("([?#]).*$", "\\1<redacted>", path)
}

.check_remote_nonempty_str <- function(val, arg_name, allow_whitespace_only = FALSE) {
  ok <- is.character(val) && length(val) == 1L && !is.na(val) &&
    if (allow_whitespace_only) nzchar(val) else nzchar(trimws(val))
  if (!ok) {
    stop(sprintf("`%s` must be a single non-empty character string.", arg_name), call. = FALSE)
  }
  val
}

#' HTTP Network Statistics, Cache, and Path-Specific Options
#'
#' Inspects and resets process-wide HTTP range-request statistics, clears the
#' `/vsicurl/` HTTP cache, and manages prefix-scoped HTTP options (such as
#' `GDAL_HTTP_HEADERS`), matching Python's `network_stats()`,
#' `reset_network_stats()`, `clear_http_cache()`, and
#' `set_path_specific_option()`. `GDAL_HTTP_HEADERS` bound via
#' `tr_set_path_specific_option()` is resolved against the initial request URL
#' or `/vsi*` name, retained across same-origin redirects, and stripped on
#' cross-origin redirects.
#'
#' @param prefix URL or path prefix.
#' @param path URL or path to query.
#' @param key Option name (e.g. `"GDAL_HTTP_HEADERS"`).
#' @param value Option string value, or `NULL` to unset.
#' @return
#' - `tr_network_stats()`: Named list with `request_count`, `received_bytes`,
#'   `sent_bytes`, `hosts`, and `files`.
#' - `tr_get_path_specific_option()`: Character string or `NA_character_`.
#' - `tr_reset_network_stats()`, `tr_clear_http_cache()`,
#'   `tr_set_path_specific_option()`, `tr_clear_path_specific_options()`:
#'   `NULL` invisibly.
#' @export
#' @examples
#' tr_reset_network_stats()
#' st <- tr_network_stats()
#' st$request_count
tr_network_stats <- function() {
  tr_network_stats_impl()
}

#' @rdname tr_network_stats
#' @export
tr_reset_network_stats <- function() {
  tr_reset_network_stats_impl()
  invisible(NULL)
}

#' @rdname tr_network_stats
#' @export
tr_clear_http_cache <- function() {
  tr_clear_http_cache_impl()
  invisible(NULL)
}

#' @rdname tr_network_stats
#' @export
tr_set_path_specific_option <- function(prefix, key, value = NULL) {
  prefix <- .check_remote_nonempty_str(prefix, "prefix", allow_whitespace_only = TRUE)
  key <- .check_remote_nonempty_str(key, "key", allow_whitespace_only = FALSE)
  if (!is.null(value)) {
    if (!is.character(value) || length(value) != 1L || is.na(value)) {
      stop("`value` must be `NULL` or a single non-`NA` character string.", call. = FALSE)
    }
    tr_set_path_specific_option_impl(prefix, key, value, FALSE)
  } else {
    tr_set_path_specific_option_impl(prefix, key, "", TRUE)
  }
  invisible(NULL)
}

#' @rdname tr_network_stats
#' @export
tr_get_path_specific_option <- function(path, key) {
  path <- .check_remote_nonempty_str(path, "path", allow_whitespace_only = TRUE)
  key <- .check_remote_nonempty_str(key, "key", allow_whitespace_only = FALSE)
  tr_get_path_specific_option_impl(path, key)
}

#' @rdname tr_network_stats
#' @export
tr_clear_path_specific_options <- function(prefix = NULL) {
  if (!is.null(prefix)) {
    prefix <- .check_remote_nonempty_str(prefix, "prefix", allow_whitespace_only = TRUE)
    tr_clear_path_specific_options_impl(prefix, TRUE)
  } else {
    tr_clear_path_specific_options_impl("", FALSE)
  }
  invisible(NULL)
}
