#!/usr/bin/env Rscript
# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT
#
# In default mode, regenerates gitignored `r/src/rust/Cargo.lock` via
# `sync-lock.sh` and verifies that `r/DESCRIPTION` and `r/src/rust/Cargo.toml`
# match the workspace version in `Cargo.toml` and that all shared crates match
# the root `Cargo.lock` (version, source, checksum). Pass `--lockfile=<path>` to
# verify an existing lockfile without regenerating it.

args <- commandArgs(trailingOnly = TRUE)
lock_arg <- grep("^--lockfile=", args, value = TRUE)
custom_lock <- if (length(lock_arg)) sub("^--lockfile=", "", lock_arg[1L]) else NULL

r_dir <- if (file.exists("DESCRIPTION") && dir.exists("../crates/terrio")) {
  normalizePath(".", mustWork = TRUE)
} else if (file.exists("r/DESCRIPTION") && dir.exists("crates/terrio")) {
  normalizePath("r", mustWork = TRUE)
} else {
  stop("Run `check-sync.R` from either the `terrio` repository root or `r/`.", call. = FALSE)
}
repo_root <- normalizePath(file.path(r_dir, ".."), mustWork = TRUE)

read_toml_section_version <- function(path, section) {
  lines <- readLines(path, warn = FALSE, encoding = "UTF-8")
  in_sec <- FALSE
  target <- paste0("[", section, "]")
  for (ln in lines) {
    tr <- trimws(sub("#.*$", "", ln))
    if (!nzchar(tr)) next
    if (startsWith(tr, "[")) {
      in_sec <- identical(tr, target)
      next
    }
    if (in_sec && grepl('^version\\s*=\\s*"[^"]+"', tr)) {
      return(sub('^version\\s*=\\s*"([^"]+)".*$', "\\1", tr))
    }
  }
  stop(sprintf("Could not find `version` under `%s` in '%s'.", target, path), call. = FALSE)
}

ws_ver <- read_toml_section_version(file.path(repo_root, "Cargo.toml"), "workspace.package")
r_desc_ver <- unname(read.dcf(file.path(r_dir, "DESCRIPTION"), fields = "Version")[1L, 1L])
r_crate_ver <- read_toml_section_version(file.path(r_dir, "src", "rust", "Cargo.toml"), "package")

if (!identical(ws_ver, r_desc_ver) || !identical(ws_ver, r_crate_ver)) {
  stop(
    sprintf(
      "Version mismatch: Cargo.toml [workspace.package]=%s, r/DESCRIPTION=%s, r/src/rust/Cargo.toml=%s.",
      ws_ver, r_desc_ver, r_crate_ver
    ),
    call. = FALSE
  )
}

if (is.null(custom_lock)) {
  rust_dir <- file.path(r_dir, "src", "rust")
  sync_status <- system2(
    "sh",
    c(shQuote(file.path(r_dir, "tools", "sync-lock.sh")), shQuote(rust_dir), shQuote(file.path(repo_root, "Cargo.lock")))
  )
  if (sync_status != 0L) {
    stop("`r/tools/sync-lock.sh` failed with exit code ", sync_status, call. = FALSE)
  }
  target_lock <- file.path(rust_dir, "Cargo.lock")
} else {
  target_lock <- normalizePath(custom_lock, mustWork = TRUE)
}

parse_cargo_lock <- function(path) {
  lines <- readLines(path, warn = FALSE, encoding = "UTF-8")
  pkgs <- list()
  cur <- list(name = "", version = "", source = "", checksum = "")
  flush_cur <- function() {
    if (nzchar(cur$name)) {
      pkgs[[length(pkgs) + 1L]] <<- cur
    }
    cur <<- list(name = "", version = "", source = "", checksum = "")
  }
  for (ln in lines) {
    tr <- trimws(ln)
    if (identical(tr, "[[package]]")) {
      flush_cur()
    } else if (grepl('^name\\s*=\\s*"', tr)) {
      cur$name <- sub('^name\\s*=\\s*"([^"]*)".*$', "\\1", tr)
    } else if (grepl('^version\\s*=\\s*"', tr)) {
      cur$version <- sub('^version\\s*=\\s*"([^"]*)".*$', "\\1", tr)
    } else if (grepl('^source\\s*=\\s*"', tr)) {
      cur$source <- sub('^source\\s*=\\s*"([^"]*)".*$', "\\1", tr)
    } else if (grepl('^checksum\\s*=\\s*"', tr)) {
      cur$checksum <- sub('^checksum\\s*=\\s*"([^"]*)".*$', "\\1", tr)
    }
  }
  flush_cur()
  pkgs
}

compat_key <- function(ver) {
  parts <- strsplit(ver, ".", fixed = TRUE)[[1L]]
  if (length(parts) >= 2L && identical(parts[1L], "0")) {
    if (length(parts) >= 3L && identical(parts[2L], "0")) {
      return(paste(parts[1:3], collapse = "."))
    }
    return(paste(parts[1:2], collapse = "."))
  }
  parts[1L]
}

root_pkgs <- parse_cargo_lock(file.path(repo_root, "Cargo.lock"))
r_pkgs <- parse_cargo_lock(target_lock)

root_by_name <- split(root_pkgs, vapply(root_pkgs, `[[`, character(1L), "name"))
mismatches <- character()
shared_count <- 0L

for (p in r_pkgs) {
  if (!nzchar(p$source)) next
  root_entries <- root_by_name[[p$name]]
  if (is.null(root_entries)) next
  p_slot <- compat_key(p$version)
  slot_entries <- Filter(function(re) identical(compat_key(re$version), p_slot), root_entries)
  if (!length(slot_entries)) next
  shared_count <- shared_count + 1L
  matched <- any(vapply(slot_entries, function(re) {
    identical(re$version, p$version) &&
      identical(re$source, p$source) &&
      identical(re$checksum, p$checksum)
  }, logical(1L)))
  if (!matched) {
    root_vers <- paste(vapply(slot_entries, `[[`, character(1L), "version"), collapse = ", ")
    mismatches <- c(
      mismatches,
      sprintf("  - %s: R lockfile has %s (%s), root Cargo.lock has %s", p$name, p$version, substr(p$checksum, 1L, 12L), root_vers)
    )
  }
}

if (length(mismatches)) {
  stop(
    paste(c("Shared crate mismatch between R Cargo.lock and root Cargo.lock:", mismatches), collapse = "\n"),
    call. = FALSE
  )
}

cat(sprintf("Version %s and %d shared Cargo.lock crate entries agree with workspace.\n", ws_ver, shared_count))
