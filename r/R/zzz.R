# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

#' @keywords internal
"_PACKAGE"

#' Upstream 'terrio' Rust Engine Version
#'
#' Returns the version string of the compiled pure-Rust `terrio` engine.
#'
#' @return A length-1 character string.
#' @export
#' @examples
#' tr_version()
tr_version <- function() {
  tr_version_impl()
}

#' Worker Thread Limit
#'
#' `tr_set_max_threads()` caps the worker threads `terrio` uses, and
#' `tr_max_threads()` returns the cap, as Python's `terrio.set_max_threads()`
#' and `terrio.max_threads()` do. `tr_set_max_threads()` must be called before
#' the first threaded operation in the session (otherwise the native thread pool
#' is already initialized and the call errors). When `_R_CHECK_LIMIT_CORES_` is
#' set, the package caps threads at 2 when it loads; a positive
#' `OMP_THREAD_LIMIT` also caps them. On WebAssembly (webR) `terrio` runs on
#' one thread: `tr_max_threads()` returns `1L` and `tr_set_max_threads()` is an
#' error.
#'
#' @param threads Positive integer thread limit.
#' @return `tr_max_threads()`: the limit, or `0L` when none is set.
#'   `tr_set_max_threads()`: the new limit, invisibly.
#' @export
#' @examples
#' tr_max_threads()
tr_set_max_threads <- function(threads) {
  if (!is.numeric(threads) || is.logical(threads) || length(threads) != 1L ||
      !is.finite(threads) || threads < 1 || threads != floor(threads) ||
      threads > .Machine$integer.max) {
    stop("`threads` must be a single positive integer.", call. = FALSE)
  }
  invisible(tr_threads_impl(as.integer(threads)))
}

#' @rdname tr_set_max_threads
#' @export
tr_max_threads <- function() {
  tr_threads_impl(0L)
}

#' List Compiled 'terrio' Format Drivers
#'
#' Returns a `data.frame` describing all raster and vector drivers compiled into
#' this build of `terrio`, together with their supported file extensions and
#' read/write capabilities.
#'
#' @param kind Optional filter: `"all"` (default), `"raster"`, or `"vector"`.
#' @param available Logical; when `TRUE` (default), includes only drivers active
#'   in this compiled feature configuration (`read | write`).
#' @return A `data.frame` with columns `name`, `long_name`, `kind`,
#'   `extensions`, `read`, and `write`.
#' @export
#' @examples
#' head(tr_drivers("raster"))
tr_drivers <- function(kind = c("all", "raster", "vector"), available = TRUE) {
  kind <- match.arg(kind)
  available <- .scalar_lgl(available, "available")
  lst <- tr_drivers_impl(available)
  df <- as.data.frame(lst, stringsAsFactors = FALSE)
  if (kind != "all") {
    df <- df[df$kind == kind, , drop = FALSE]
    rownames(df) <- NULL
  }
  df
}

.tr_xptr_dead <- function(handle) {
  if (is.null(handle) || !is.environment(handle) || is.null(handle$.ptr)) {
    return(TRUE)
  }
  tr_is_null_xptr_impl(handle$.ptr)
}
