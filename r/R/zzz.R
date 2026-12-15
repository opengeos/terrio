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

#' Query or Configure 'terrio' Worker Threads
#'
#' Gets or sets the maximum number of worker threads used by internal `terrio`
#' parallel operations. When `_R_CHECK_LIMIT_CORES_` is active, `terrio`
#' automatically caps threads at `2` during package load.
#'
#' @param n Optional positive integer thread limit, or `NULL` to query the
#'   current limit (`0L` if unconstrained by an explicit cap).
#' @return Integer scalar giving the active thread limit (`0L` when default
#'   pool sizing is active).
#' @export
#' @examples
#' tr_threads()
tr_threads <- function(n = NULL) {
  n_int <- if (is.null(n)) 0L else as.integer(n)[1L]
  tr_threads_impl(n_int)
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
  lst <- tr_drivers_impl(isTRUE(available))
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
