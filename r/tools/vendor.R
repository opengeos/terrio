#!/usr/bin/env Rscript
# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT
#
# Generate pruned src/rust/vendor.tar.xz, inst/AUTHORS, and inst/COPYRIGHTS for CRAN offline builds.

rust_dir <- normalizePath("src/rust", mustWork = TRUE)
`%||%` <- function(a, b) if (is.null(a)) b else a
vendor_dir <- file.path(rust_dir, "vendor")
archive_path <- file.path(rust_dir, "vendor.tar.xz")

unlink(vendor_dir, recursive = TRUE)

status <- system2(
  "cargo",
  c("vendor", "--locked", shQuote(vendor_dir), "--manifest-path", shQuote(file.path(rust_dir, "Cargo.toml"))),
  stdout = FALSE
)
if (status != 0L) {
  unlink(vendor_dir, recursive = TRUE)
  stop("cargo vendor --locked failed with exit code ", status, call. = FALSE)
}

crates <- sort(list.dirs(vendor_dir, full.names = TRUE, recursive = FALSE))
entries <- character(0)
license_counts <- list()

extract_field <- function(lines, key) {
  hit <- grep(paste0("^\\s*", key, "\\s*="), lines, value = TRUE)
  if (!length(hit)) return("")
  val <- sub(paste0("^\\s*", key, "\\s*=\\s*"), "", hit[1L])
  val <- sub("\\s*#.*$", "", val)
  gsub('^"|"$|^\'|\'$', "", trimws(val))
}

extract_authors <- function(lines, crate_name, repo) {
  start_idx <- grep("^\\s*authors\\s*=\\s*\\[", lines)
  if (length(start_idx)) {
    i0 <- start_idx[1L]
    acc <- character(0)
    for (k in seq.int(i0, length(lines))) {
      acc <- c(acc, lines[k])
      if (grepl("\\]", lines[k])) break
    }
    joined <- paste(acc, collapse = " ")
    inside <- sub("^.*?\\[", "", joined)
    inside <- sub("\\].*$", "", inside)
    inside <- gsub("<[^>]*>", "", inside)
    parts <- trimws(gsub('["\']', "", strsplit(inside, ",", fixed = TRUE)[[1L]]))
    parts <- parts[nzchar(parts)]
    if (length(parts)) {
      return(paste(parts, collapse = ", "))
    }
  }
  if (nzchar(repo)) {
    owner <- sub("^https?://[^/]+/([^/]+).*$", "\\1", repo)
    if (nzchar(owner) && !identical(owner, repo)) {
      return(sprintf("%s (%s contributors)", owner, crate_name))
    }
  }
  sprintf("%s contributors", crate_name)
}

for (crate_path in crates) {
  toml_path <- file.path(crate_path, "Cargo.toml")
  if (!file.exists(toml_path)) next
  lines <- readLines(toml_path, warn = FALSE, encoding = "UTF-8")
  nm <- extract_field(lines, "name")
  ver <- extract_field(lines, "version")
  lic <- extract_field(lines, "license")
  if (!nzchar(lic)) {
    lic_file <- extract_field(lines, "license-file")
    lic <- if (nzchar(lic_file)) paste0("file:", lic_file) else "MIT OR Apache-2.0"
  }
  repo <- extract_field(lines, "repository")
  auth <- extract_authors(lines, nm, repo)

  entries <- c(entries, sprintf("- %s %s (%s): %s", nm, ver, lic, auth))
  license_counts[[lic]] <- (license_counts[[lic]] %||% 0L) + 1L

  # Prune non-compiled test/bench/example directories (never prune doc/docs due to include_str!)
  prune_dirs <- file.path(crate_path, c("tests", "benches", "examples", ".github"))
  unlink(prune_dirs[dir.exists(prune_dirs)], recursive = TRUE)

  # Rewrite .cargo-checksum.json with empty file map so Cargo accepts pruned crate
  csum_path <- file.path(crate_path, ".cargo-checksum.json")
  if (file.exists(csum_path)) {
    raw_csum <- paste(readLines(csum_path, warn = FALSE), collapse = "")
    pkg_hash <- regmatches(raw_csum, regexpr('"package"\\s*:\\s*"[0-9a-fA-F]+"', raw_csum))
    if (length(pkg_hash) == 1L && nzchar(pkg_hash)) {
      writeLines(sprintf('{"files":{},%s}', pkg_hash), csum_path, useBytes = TRUE)
    } else {
      writeLines('{"files":{},"package":null}', csum_path, useBytes = TRUE)
    }
  }
}

engine_license <- "MIT AND MPL-2.0 AND Apache-2.0"
terrio_vendor_toml <- file.path(vendor_dir, "terrio", "Cargo.toml")
if (file.exists(terrio_vendor_toml)) {
  tl <- extract_field(readLines(terrio_vendor_toml, warn = FALSE, encoding = "UTF-8"), "license")
  if (nzchar(tl)) engine_license <- tl
}

notice_terrio <- file.path(vendor_dir, "terrio", "NOTICE")
notice_crs <- file.path(vendor_dir, "terrio-crs", "NOTICE")

authors_lines <- c(
  "Authors of vendored Rust crates included in terrio:",
  "",
  entries
)
lic_summary <- sprintf("  * %s (%d crate(s))", names(license_counts), unlist(license_counts))
copyrights_lines <- c(
  "Copyright and license summary for R package 'terrio':",
  "",
  "- R package bindings ('terrio'):",
  "  Copyright (c) 2026 Qiusheng Wu and Terrio contributors (MIT).",
  "",
  sprintf("- Upstream 'terrio' Rust geospatial engine (%s):", engine_license),
  "  Copyright (c) 2026 Qiusheng Wu and Terrio contributors.",
  "  Upstream 'terrio' includes pure-Rust ports and adaptations from GDAL, PROJ,",
  "  exactextract (Apache-2.0), and c-blosc/FastLZ (BSD-3-Clause/MIT);",
  "  see installed NOTICE.terrio and NOTICE.terrio-crs files (inst/NOTICE.terrio,",
  "  inst/NOTICE.terrio-crs).",
  "",
  "- License distribution across vendored Rust crates (full attribution in inst/AUTHORS):",
  sort(lic_summary)
)

tmp_notice_terrio <- if (file.exists(notice_terrio)) readLines(notice_terrio, warn = FALSE, encoding = "UTF-8") else NULL
tmp_notice_crs <- if (file.exists(notice_crs)) readLines(notice_crs, warn = FALSE, encoding = "UTF-8") else NULL

Sys.setenv(COPYFILE_DISABLE = "1")
tmp_archive_name <- "vendor.tar.xz.tmp"
tmp_archive_path <- file.path(rust_dir, tmp_archive_name)
unlink(tmp_archive_path, force = TRUE)

old_wd <- setwd(rust_dir)
tar_args <- c("--owner=0", "--group=0", "--numeric-owner", "-cJf", tmp_archive_name, "vendor")
tar_status <- system2("tar", tar_args)
if (tar_status != 0L) {
  unlink(tmp_archive_name, force = TRUE)
  # Fallback for non-GNU tar implementations lacking --owner/--numeric-owner
  tar_status <- system2("tar", c("-cJf", tmp_archive_name, "vendor"))
}
unlink("vendor", recursive = TRUE)
setwd(old_wd)

if (tar_status != 0L || !file.exists(tmp_archive_path)) {
  unlink(tmp_archive_path, force = TRUE)
  stop("tar -cJf vendor.tar.xz failed; previous archive and attribution files left intact.", call. = FALSE)
}
if (!file.rename(tmp_archive_path, archive_path)) {
  if (!file.copy(tmp_archive_path, archive_path, overwrite = TRUE)) {
    unlink(tmp_archive_path, force = TRUE)
    stop("Failed to publish vendor.tar.xz from temporary archive.", call. = FALSE)
  }
  unlink(tmp_archive_path, force = TRUE)
}

dir.create("inst", showWarnings = FALSE)
writeLines(authors_lines, "inst/AUTHORS", useBytes = TRUE)
writeLines(copyrights_lines, "inst/COPYRIGHTS", useBytes = TRUE)
if (!is.null(tmp_notice_terrio)) writeLines(tmp_notice_terrio, "inst/NOTICE.terrio", useBytes = TRUE)
if (!is.null(tmp_notice_crs)) writeLines(tmp_notice_crs, "inst/NOTICE.terrio-crs", useBytes = TRUE)

message(sprintf(
  "Created src/rust/vendor.tar.xz (%.2f MB), inst/AUTHORS, inst/COPYRIGHTS, and NOTICE files (%d crates).",
  file.info(archive_path)$size / 1024^2,
  length(entries)
))
