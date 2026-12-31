#!/usr/bin/env Rscript
# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT
#
# Stage an isolated standalone offline R source tarball (`terrio_<version>.tar.gz`)
# from the monorepo checkout without modifying any tracked repository files.
# Optional flags:
#   --out-dir=<dir>    Directory for the built tarball (default: ".")
#   --stage-dir=<dir>  Persistent external directory for the standalone R package
#                      (preserves `.git`, `*.Rproj`, `.Rproj.user`, and `cran-comments.md`)
#   --no-build         Stage only (skip `R CMD build`; useful with `--stage-dir=`)
#   --source           Stage a standalone plain-source package in `--stage-dir=`
#                      with `src/rust/crates/` and `src/rust/Cargo.lock`, and no
#                      `vendor/`, `vendor.tar.xz`, or `tools/` (implies `--no-build`)

`%||%` <- function(a, b) if (is.null(a)) b else a

args <- commandArgs(trailingOnly = TRUE)
out_arg <- grep("^--out-dir=", args, value = TRUE)
stage_arg <- grep("^--stage-dir=", args, value = TRUE)
source_mode <- "--source" %in% args
no_build <- ("--no-build" %in% args) || source_mode
if (source_mode && !length(stage_arg)) {
  stop("`--source` requires `--stage-dir=<dir>`.", call. = FALSE)
}
if (no_build && !length(stage_arg)) {
  stop("`--no-build` requires `--stage-dir=<dir>`; without it the staged package is deleted on exit.", call. = FALSE)
}
if (no_build && length(out_arg)) {
  stop("`--out-dir=` cannot be combined with `--no-build` or `--source`.", call. = FALSE)
}

r_dir <- if (file.exists("DESCRIPTION") && dir.exists("../crates/terrio")) {
  normalizePath(".", winslash = "/", mustWork = TRUE)
} else if (file.exists("r/DESCRIPTION") && dir.exists("crates/terrio")) {
  normalizePath("r", winslash = "/", mustWork = TRUE)
} else {
  stop("Run `vendor.R` from either the `terrio` repository root or `r/`.", call. = FALSE)
}
repo_root <- normalizePath(file.path(r_dir, ".."), winslash = "/", mustWork = TRUE)

out_raw <- if (length(out_arg)) sub("^--out-dir=", "", out_arg[1L]) else "."
if (!no_build) {
  if (length(out_arg) && !nzchar(out_raw)) {
    stop("`--out-dir=` requires a non-empty directory path.", call. = FALSE)
  }
  if (file.exists(out_raw) && !dir.exists(out_raw)) {
    stop("`--out-dir` names an existing file, not a directory: ", out_raw, call. = FALSE)
  }
}

resolve_stage_path <- function(p) {
  p <- gsub("\\\\", "/", p)
  parts <- character()
  cur <- p
  while (!dir.exists(cur)) {
    parent <- dirname(cur)
    if (identical(parent, cur)) break
    parts <- c(basename(cur), parts)
    cur <- parent
  }
  out <- normalizePath(cur, winslash = "/", mustWork = TRUE)
  for (seg in parts) {
    if (identical(seg, ".") || !nzchar(seg)) next
    if (identical(seg, "..")) {
      out <- dirname(out)
    } else {
      out <- file.path(out, seg)
    }
  }
  out
}

work_root <- tempfile("terrio_vendor_work_")
dir.create(work_root, recursive = TRUE)
on.exit(unlink(work_root, recursive = TRUE, expand = FALSE), add = TRUE)

preserved_existing <- character(0)
if (length(stage_arg)) {
  stage_raw <- sub("^--stage-dir=", "", stage_arg[1L])
  if (!nzchar(stage_raw)) {
    stop("`--stage-dir=` requires a non-empty directory path.", call. = FALSE)
  }
  candidate_pkg <- resolve_stage_path(stage_raw)
  if (identical(candidate_pkg, repo_root) ||
      identical(candidate_pkg, r_dir) ||
      startsWith(paste0(repo_root, "/"), paste0(candidate_pkg, "/")) ||
      startsWith(paste0(candidate_pkg, "/"), paste0(repo_root, "/"))) {
    stop("`--stage-dir` must point to an external directory outside the `terrio` monorepo checkout.", call. = FALSE)
  }
  if (!no_build) {
    candidate_out <- resolve_stage_path(out_raw)
    if (identical(candidate_out, candidate_pkg) ||
        startsWith(paste0(candidate_out, "/"), paste0(candidate_pkg, "/"))) {
      stop("`--out-dir` must not lie inside `--stage-dir`.", call. = FALSE)
    }
  }
  if (file.exists(stage_raw) && !dir.exists(stage_raw)) {
    stop("`--stage-dir` names an existing file, not a directory: ", stage_raw, call. = FALSE)
  }
  dir.create(stage_raw, recursive = TRUE, showWarnings = FALSE)
  if (!dir.exists(stage_raw)) {
    stop("Failed to create `--stage-dir` directory: ", stage_raw, call. = FALSE)
  }
  stage_pkg <- normalizePath(stage_raw, winslash = "/", mustWork = TRUE)
  if (identical(stage_pkg, repo_root) ||
      identical(stage_pkg, r_dir) ||
      startsWith(paste0(repo_root, "/"), paste0(stage_pkg, "/")) ||
      startsWith(paste0(stage_pkg, "/"), paste0(repo_root, "/"))) {
    stop("`--stage-dir` must point to an external directory outside the `terrio` monorepo checkout.", call. = FALSE)
  }
  existing_entries <- list.files(stage_pkg, all.files = TRUE, no.. = TRUE)
  if (length(existing_entries)) {
    desc_pkg <- tryCatch(
      unname(read.dcf(file.path(stage_pkg, "DESCRIPTION"), fields = "Package")[1L, 1L]),
      error = function(e) NA_character_
    )
    if (!identical(desc_pkg, "terrio")) {
      stop(
        "Refusing to overwrite non-empty `--stage-dir` that is not a staged `terrio` package: ",
        stage_pkg,
        call. = FALSE
      )
    }
  }
  keep_existing <- c(".git", ".Rproj.user", "cran-comments.md", grep("\\.Rproj$", existing_entries, value = TRUE))
  preserved_existing <- intersect(existing_entries, keep_existing)
  to_clean <- setdiff(existing_entries, keep_existing)
  if (length(to_clean)) {
    clean_paths <- file.path(stage_pkg, to_clean)
    clean_status <- unlink(clean_paths, recursive = TRUE, force = TRUE, expand = FALSE)
    if (clean_status != 0L || any(file.exists(clean_paths))) {
      stop("Failed to clear existing `--stage-dir` contents: ", stage_pkg, call. = FALSE)
    }
  }
} else {
  stage_pkg <- file.path(work_root, "terrio")
  dir.create(stage_pkg, recursive = TRUE)
}

# Copy clean R package files into staging (excluding build outputs and preserved stage files)
r_entries <- list.files(r_dir, all.files = TRUE, no.. = TRUE)
r_entries <- setdiff(r_entries, c(".Rproj.user", ".Rhistory", ".RData", preserved_existing))
for (ent in r_entries) {
  ok <- file.copy(file.path(r_dir, ent), stage_pkg, recursive = TRUE)
  if (!isTRUE(ok) || !file.exists(file.path(stage_pkg, ent))) {
    stop(sprintf("Failed to copy '%s' into staged directory '%s'.", ent, stage_pkg), call. = FALSE)
  }
}
stage_src_artifacts <- list.files(
  file.path(stage_pkg, "src"),
  pattern = "\\.(o|so|dll)$",
  full.names = TRUE
)
unlink(
  c(
    file.path(stage_pkg, "src", "Makevars"),
    file.path(stage_pkg, "src", "Makevars.win"),
    stage_src_artifacts,
    file.path(stage_pkg, "src", "rust", "target"),
    file.path(stage_pkg, "src", "rust", "vendor"),
    file.path(stage_pkg, "src", "rust", "engine"),
    file.path(stage_pkg, "src", "rust", "crates"),
    file.path(stage_pkg, "src", "rust", ".cargo")
  ),
  recursive = TRUE,
  expand = FALSE
)

# Package local `crates/terrio` and `crates/terrio-crs` via `cargo package --no-verify`
# so Cargo materializes all `*.workspace = true` fields into standalone manifests.
stage_rust <- file.path(stage_pkg, "src", "rust")
crates_subdir <- if (source_mode) "crates" else "engine"
stage_engine <- file.path(stage_rust, crates_subdir)
dir.create(stage_engine, recursive = TRUE)
pkg_target <- file.path(work_root, "pkg_target")

pkg_status <- system2(
  "cargo",
  c(
    "package", "--no-verify", "--allow-dirty", "--locked", "--offline",
    "--manifest-path", shQuote(file.path(repo_root, "Cargo.toml")),
    "--target-dir", shQuote(pkg_target),
    "-p", "terrio-crs", "-p", "terrio"
  ),
  stdout = FALSE
)
if (pkg_status != 0L) {
  pkg_status <- system2(
    "cargo",
    c(
      "package", "--no-verify", "--allow-dirty", "--locked",
      "--manifest-path", shQuote(file.path(repo_root, "Cargo.toml")),
      "--target-dir", shQuote(pkg_target),
      "-p", "terrio-crs", "-p", "terrio"
    ),
    stdout = FALSE
  )
}
if (pkg_status != 0L) {
  stop("cargo package --no-verify failed for local terrio crates with exit code ", pkg_status, call. = FALSE)
}

crate_archives <- list.files(file.path(pkg_target, "package"), pattern = "\\.crate$", full.names = TRUE)
for (arch in crate_archives) {
  utils::untar(arch, exdir = stage_engine)
}
terrio_unpacked <- list.files(stage_engine, pattern = "^terrio-[0-9]", full.names = TRUE)[1L]
crs_unpacked <- list.files(stage_engine, pattern = "^terrio-crs-[0-9]", full.names = TRUE)[1L]
if (is.na(terrio_unpacked) || !file.rename(terrio_unpacked, file.path(stage_engine, "terrio"))) {
  stop("Failed to stage the terrio crate from its cargo package archive.", call. = FALSE)
}
if (is.na(crs_unpacked) || !file.rename(crs_unpacked, file.path(stage_engine, "terrio-crs"))) {
  stop("Failed to stage the terrio-crs crate from its cargo package archive.", call. = FALSE)
}

for (cname in c("terrio", "terrio-crs")) {
  cpath <- file.path(stage_engine, cname)
  unlink(
    file.path(cpath, c("tests", "benches", "examples", ".github", "Cargo.toml.orig", ".cargo_vcs_info.json")),
    recursive = TRUE,
    expand = FALSE
  )
  ctoml <- file.path(cpath, "Cargo.toml")
  clines <- readLines(ctoml, warn = FALSE, encoding = "UTF-8")
  clines <- clines[!grepl("^\\s*readme\\s*=", clines)]
  keep_line <- rep(TRUE, length(clines))
  drop_sec <- FALSE
  for (li in seq_along(clines)) {
    ln <- clines[li]
    if (grepl("^\\s*\\[", ln)) {
      drop_sec <- grepl("^\\s*(\\[\\[bench\\]\\]|\\[\\[test\\]\\]|\\[(target\\..*\\.)?dev-dependencies(\\.|\\]))", ln)
    }
    if (drop_sec) keep_line[li] <- FALSE
  }
  clines <- clines[keep_line]
  if (identical(cname, "terrio")) {
    hdr_idx <- grep("^\\s*\\[dependencies\\.terrio-crs\\]\\s*$", clines)
    if (length(hdr_idx)) {
      i0 <- hdr_idx[1L]
      clines <- append(clines, 'path = "../terrio-crs"', after = i0)
    } else {
      clines <- sub('^(\\s*terrio-crs\\s*=\\s*\\{)', '\\1 path = "../terrio-crs",', clines)
    }
  }
  writeLines(clines, ctoml, useBytes = TRUE)
}

# Repoint ONLY the staged R crate manifest at `engine/terrio` (or `crates/terrio` in `--source` mode)
r_toml <- file.path(stage_rust, "Cargo.toml")
r_toml_lines <- readLines(r_toml, warn = FALSE, encoding = "UTF-8")
r_toml_lines <- sub('path\\s*=\\s*"\\.\\./\\.\\./\\.\\./crates/terrio"', sprintf('path = "%s/terrio"', crates_subdir), r_toml_lines)
writeLines(r_toml_lines, r_toml, useBytes = TRUE)

# Synchronize the staged lockfile from the root Cargo.lock so every shared crate
# in the vendored tarball matches the workspace lockfile versions exactly.
lock_status <- system2(
  "sh",
  c(
    shQuote(file.path(r_dir, "tools", "sync-lock.sh")),
    shQuote(stage_rust),
    shQuote(file.path(repo_root, "Cargo.lock"))
  )
)
if (lock_status != 0L) {
  stop("Failed to synchronize staged Cargo.lock with root Cargo.lock.", call. = FALSE)
}

rscript_bin <- file.path(R.home("bin"), "Rscript")
verify_status <- system2(
  rscript_bin,
  c(
    shQuote(file.path(r_dir, "tools", "check-sync.R")),
    shQuote(paste0("--lockfile=", file.path(stage_rust, "Cargo.lock")))
  )
)
if (verify_status != 0L) {
  stop("Staged Cargo.lock failed workspace version or shared-crate parity check.", call. = FALSE)
}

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

annotate_license_choice <- function(lic) {
  if (grepl("\\bOR\\b", lic) && grepl("\\bMIT\\b", lic)) {
    return(sprintf("%s [selected: MIT]", lic))
  }
  lic
}

read_crate_meta <- function(crate_path, label = "crate") {
  toml_path <- file.path(crate_path, "Cargo.toml")
  if (!file.exists(toml_path)) {
    stop(sprintf("Missing `Cargo.toml` in %s '%s'.", label, crate_path), call. = FALSE)
  }
  lines <- readLines(toml_path, warn = FALSE, encoding = "UTF-8")
  nm <- extract_field(lines, "name")
  ver <- extract_field(lines, "version")
  lic <- extract_field(lines, "license")
  lic_file <- extract_field(lines, "license-file")
  if (!nzchar(lic)) {
    if (!nzchar(lic_file)) {
      stop(sprintf("Missing `license` / `license-file` metadata in %s '%s'; explicit audit required.", label, nm), call. = FALSE)
    }
    lic <- paste0("file:", lic_file)
  }
  lic_recorded <- annotate_license_choice(lic)
  repo <- extract_field(lines, "repository")
  auth <- extract_authors(lines, nm, repo)
  list(
    toml_path = toml_path,
    lines = lines,
    name = nm,
    version = ver,
    license = lic_recorded,
    license_file = lic_file,
    entry = sprintf("- %s %s (%s): %s", nm, ver, lic_recorded, auth)
  )
}

if (source_mode) {
  engine_crates <- file.path(stage_engine, c("terrio", "terrio-crs"))
  entries <- vapply(
    engine_crates,
    function(crate_path) read_crate_meta(crate_path, "crate")$entry,
    character(1L),
    USE.NAMES = FALSE
  )

  dir.create(file.path(stage_pkg, "inst"), showWarnings = FALSE)
  writeLines(
    c(
      "Authors of included terrio Rust crates (third-party crates are not bundled):",
      "",
      entries
    ),
    file.path(stage_pkg, "inst", "AUTHORS"),
    useBytes = TRUE
  )
  base_copyrights <- readLines(file.path(stage_pkg, "inst", "COPYRIGHTS"), warn = FALSE, encoding = "UTF-8")
  sec4_start <- grep("^   Standalone source archives generated by 'tools/vendor\\.R'", base_copyrights)
  if (length(sec4_start)) {
    copyrights_lines <- c(
      base_copyrights[seq_len(sec4_start[1L] - 1L)],
      "   Third-party Rust crates are not bundled in this plain-source package;",
      "   Cargo fetches them at build time using 'src/rust/Cargo.lock'."
    )
  } else {
    copyrights_lines <- c(
      base_copyrights,
      "",
      "Third-party Rust crates are not bundled in this plain-source package;",
      "Cargo fetches them at build time using 'src/rust/Cargo.lock'."
    )
  }
  writeLines(copyrights_lines, file.path(stage_pkg, "inst", "COPYRIGHTS"), useBytes = TRUE)
  if (!isTRUE(file.copy(file.path(repo_root, "crates", "terrio", "NOTICE"), file.path(stage_pkg, "inst", "NOTICE.terrio"), overwrite = TRUE))) {
    stop("Failed to copy `crates/terrio/NOTICE` into `inst/NOTICE.terrio`.", call. = FALSE)
  }
  if (!isTRUE(file.copy(file.path(repo_root, "crates", "terrio-crs", "NOTICE"), file.path(stage_pkg, "inst", "NOTICE.terrio-crs"), overwrite = TRUE))) {
    stop("Failed to copy `crates/terrio-crs/NOTICE` into `inst/NOTICE.terrio-crs`.", call. = FALSE)
  }

  unlink(
    c(
      file.path(stage_pkg, "tools"),
      file.path(stage_rust, "vendor"),
      file.path(stage_rust, "vendor.tar.xz"),
      file.path(stage_rust, "engine")
    ),
    recursive = TRUE,
    expand = FALSE
  )

  message(sprintf(
    "Staged standalone plain-source R package directory: %s (src/rust/crates/ with %d crates; no vendor.tar.xz or tools/).",
    stage_pkg,
    length(entries)
  ))
  quit(save = "no", status = 0L)
}

vendor_dir <- file.path(stage_rust, "vendor")
status <- system2(
  "cargo",
  c("vendor", "--locked", shQuote(vendor_dir), "--manifest-path", shQuote(r_toml)),
  stdout = FALSE
)
if (status != 0L) {
  stop("cargo vendor --locked failed in staging directory with exit code ", status, call. = FALSE)
}

cargo_tree_pkgs <- function(manifest_path, offline = FALSE, vdir = NULL, extra_features = "") {
  cmd_args <- c(
    "tree", "--locked", "--all-features", "--target", "all",
    "-e", "normal,build", "--prefix", "none", "-f", shQuote("{p}"),
    "--manifest-path", shQuote(manifest_path)
  )
  extra_features <- trimws(extra_features)
  if (nzchar(extra_features)) {
    cmd_args <- c(cmd_args, "--features", shQuote(extra_features))
  }
  if (isTRUE(offline)) {
    abs_vdir <- normalizePath(vdir, winslash = "/", mustWork = TRUE)
    toml_vdir <- gsub('"', '\\"', gsub("\\", "\\\\", abs_vdir, fixed = TRUE), fixed = TRUE)
    cmd_args <- c(
      cmd_args,
      "--offline",
      "--config", shQuote('source.crates-io.replace-with="vendored-sources"'),
      "--config", shQuote(sprintf('source.vendored-sources.directory="%s"', toml_vdir))
    )
  }
  err_file <- tempfile("terrio_cargo_tree_err_")
  on.exit(unlink(err_file, force = TRUE), add = TRUE)
  out <- suppressWarnings(system2("cargo", cmd_args, stdout = TRUE, stderr = err_file))
  exit_status <- attr(out, "status")
  if (!is.null(exit_status) && exit_status != 0L) {
    err_txt <- if (file.exists(err_file)) paste(readLines(err_file, warn = FALSE), collapse = "\n") else ""
    detail <- if (nzchar(trimws(err_txt))) paste0("\n", err_txt) else ""
    stop(sprintf("cargo tree failed (offline=%s) with exit code %d.%s", offline, exit_status, detail), call. = FALSE)
  }
  out <- trimws(out)
  out <- out[nzchar(out)]
  keys <- vapply(out, function(line) {
    toks <- strsplit(line, "\\s+")[[1L]]
    if (length(toks) < 2L) return("")
    paste(toks[1L], sub("^v", "", toks[2L]))
  }, character(1L), USE.NAMES = FALSE)
  res <- sort(unique(keys[nzchar(keys)]))
  if (!length(res)) {
    stop(sprintf("cargo tree (offline=%s) reported no packages; refusing to stub vendored crates.", offline), call. = FALSE)
  }
  res
}

update_toml_ml_delim <- function(ln, delim) {
  if (!grepl('"""', ln, fixed = TRUE) && !grepl("'''", ln, fixed = TRUE)) {
    return(delim)
  }
  chars <- strsplit(ln, "", fixed = TRUE)[[1L]]
  n <- length(chars)
  i <- 1L
  in_single <- ""
  while (i <= n) {
    ch <- chars[i]
    if (nzchar(delim)) {
      if (identical(delim, '"""') && ch == "\\") {
        i <- i + 2L
        next
      }
      if (i + 2L <= n && paste0(chars[i:(i + 2L)], collapse = "") == delim) {
        q <- substr(delim, 1L, 1L)
        while (i + 3L <= n && identical(chars[i + 3L], q)) {
          i <- i + 1L
        }
        delim <- ""
        i <- i + 3L
        next
      }
      i <- i + 1L
      next
    }
    if (nzchar(in_single)) {
      if (identical(in_single, '"') && ch == "\\") {
        i <- i + 2L
        next
      }
      if (identical(ch, in_single)) {
        in_single <- ""
      }
      i <- i + 1L
      next
    }
    if (ch == "#") break
    if (i + 2L <= n) {
      tri <- paste0(chars[i:(i + 2L)], collapse = "")
      if (identical(tri, '"""') || identical(tri, "'''")) {
        delim <- tri
        i <- i + 3L
        next
      }
    }
    if (ch == '"' || ch == "'") {
      in_single <- ch
    }
    i <- i + 1L
  }
  delim
}

# Line-based TOML section stripper for unused vendored manifests; tracks
# multi-line strings so embedded `[` lines are not mistaken for table headers,
# and the offline `cargo tree` check below validates every rewritten manifest.
strip_unused_manifest <- function(lines) {
  keep_line <- rep(TRUE, length(lines))
  drop_sec <- FALSE
  ml_delim <- ""
  for (li in seq_along(lines)) {
    ln <- lines[li]
    if (!nzchar(ml_delim) && grepl("^\\s*\\[.*\\]\\s*(#.*)?$", ln)) {
      drop_sec <- grepl(
        "^\\s*(\\[\\[(bin|example|test|bench)\\]\\]|\\[(target\\..*\\.)?dev-dependencies(\\.|\\]))",
        ln
      )
    }
    if (drop_sec) keep_line[li] <- FALSE
    ml_delim <- update_toml_ml_delim(ln, ml_delim)
  }
  drop_dev_dependency_features(lines[keep_line], lines[!keep_line])
}

# A feature may enable one of a dev-dependency (`"hex-simd/unstable"`), which Cargo refuses once the
# dev-dependency is gone.
drop_dev_dependency_features <- function(kept, dropped) {
  dep_names <- function(lines, table) {
    pat <- paste0("^\\s*\\[(target\\..*\\.)?", table, "\\.\"?([A-Za-z0-9_-]+)\"?\\]\\s*(#.*)?$")
    sub(pat, "\\2", grep(pat, lines, value = TRUE))
  }
  gone <- setdiff(dep_names(dropped, "dev-dependencies"), c(dep_names(kept, "dependencies"), dep_names(kept, "build-dependencies")))
  if (length(gone) == 0L) return(kept)
  headers <- grepl("^\\s*\\[.*\\]\\s*(#.*)?$", kept)
  in_features <- c("", sub("\\s*(#.*)?$", "", trimws(kept[headers])))[cumsum(headers) + 1L] == "[features]"
  pat <- paste0("\"(", paste(gone, collapse = "|"), ")\\??/[^\"]*\"\\s*,?\\s*")
  kept[in_features] <- gsub(pat, "", kept[in_features])
  kept
}

has_toml_section <- function(lines, section_header) {
  ml_delim <- ""
  pat <- paste0("^\\s*\\[", section_header, "\\]\\s*(#.*)?$")
  for (ln in lines) {
    if (!nzchar(ml_delim) && grepl(pat, ln)) return(TRUE)
    ml_delim <- update_toml_ml_delim(ln, ml_delim)
  }
  FALSE
}

extract_section_field <- function(lines, section_header, key) {
  in_sec <- FALSE
  ml_delim <- ""
  for (ln in lines) {
    if (!nzchar(ml_delim) && grepl("^\\s*\\[.*\\]\\s*(#.*)?$", ln)) {
      in_sec <- grepl(paste0("^\\s*\\[", section_header, "\\]\\s*(#.*)?$"), ln)
      ml_delim <- update_toml_ml_delim(ln, ml_delim)
      next
    }
    if (!nzchar(ml_delim) && in_sec && grepl(paste0("^\\s*", key, "\\s*="), ln)) {
      val <- sub(paste0("^\\s*", key, "\\s*=\\s*"), "", ln)
      val <- sub("\\s*#.*$", "", val)
      return(trimws(val))
    }
    ml_delim <- update_toml_ml_delim(ln, ml_delim)
  }
  ""
}

find_stub_targets <- function(lines, crate_path) {
  targets <- character(0)
  has_lib_sec <- has_toml_section(lines, "lib")
  if (has_lib_sec) {
    lib_path <- gsub('^"|"$|^\'|\'$', "", extract_section_field(lines, "lib", "path"))
    targets <- c(targets, if (nzchar(lib_path)) lib_path else "src/lib.rs")
  } else if (file.exists(file.path(crate_path, "src", "lib.rs"))) {
    targets <- c(targets, "src/lib.rs")
  }

  raw_build <- extract_section_field(lines, "package", "build")
  if (nzchar(raw_build)) {
    if (!identical(raw_build, "false") && !identical(raw_build, '"false"') && !identical(raw_build, "'false'")) {
      build_path <- gsub('^"|"$|^\'|\'$', "", raw_build)
      if (nzchar(build_path)) targets <- c(targets, build_path)
    }
  } else if (file.exists(file.path(crate_path, "build.rs"))) {
    targets <- c(targets, "build.rs")
  }
  unique(targets)
}

rewrite_empty_checksum <- function(csum_path) {
  if (!file.exists(csum_path)) return(invisible(NULL))
  if (has_jsonlite) {
    csum_obj <- jsonlite::fromJSON(csum_path, simplifyVector = FALSE)
    csum_obj$files <- structure(list(), names = character(0))
    writeLines(jsonlite::toJSON(csum_obj, auto_unbox = TRUE), csum_path, useBytes = TRUE)
  } else {
    raw_csum <- paste(readLines(csum_path, warn = FALSE), collapse = "")
    pkg_hash <- regmatches(raw_csum, regexpr('"package"\\s*:\\s*("[0-9a-fA-F]+"|null)', raw_csum))
    if (length(pkg_hash) == 1L && nzchar(pkg_hash)) {
      writeLines(sprintf('{"files":{},%s}', pkg_hash), csum_path, useBytes = TRUE)
    } else if (!grepl('"package"\\s*:', raw_csum)) {
      writeLines('{"files":{}}', csum_path, useBytes = TRUE)
    } else {
      stop(sprintf("Failed to parse package hash in '%s'; install `jsonlite` or inspect checksum file.", csum_path), call. = FALSE)
    }
  }
}

extra_features <- trimws(Sys.getenv("SAVVY_FEATURES", unset = ""))
used_pkgs <- cargo_tree_pkgs(r_toml, offline = FALSE, extra_features = extra_features)

has_jsonlite <- requireNamespace("jsonlite", quietly = TRUE)
engine_crates <- file.path(stage_engine, c("terrio", "terrio-crs"))
crates <- c(
  engine_crates,
  sort(list.dirs(vendor_dir, full.names = TRUE, recursive = FALSE))
)
entries <- character(0)
license_counts <- list()
stub_count <- 0L

for (crate_path in crates) {
  toml_path <- file.path(crate_path, "Cargo.toml")
  if (!file.exists(toml_path)) next
  meta <- read_crate_meta(crate_path, "vendored crate")
  lines <- meta$lines
  nm <- meta$name
  ver <- meta$version
  lic_file <- meta$license_file
  lic_recorded <- meta$license

  entries <- c(entries, meta$entry)
  license_counts[[lic_recorded]] <- (license_counts[[lic_recorded]] %||% 0L) + 1L

  csum_path <- file.path(crate_path, ".cargo-checksum.json")
  is_engine <- crate_path %in% engine_crates
  pkg_key <- paste(nm, ver)

  if (!is_engine && !(pkg_key %in% used_pkgs)) {
    stub_count <- stub_count + 1L
    stub_targets <- find_stub_targets(lines, crate_path)
    writeLines(strip_unused_manifest(lines), toml_path, useBytes = TRUE)
    rewrite_empty_checksum(csum_path)

    existing <- list.files(crate_path, full.names = TRUE, all.files = TRUE, no.. = TRUE)
    keep_license <- existing[
      grepl("^(licen[cs]es?|unlicen[cs]e|copying|notice|copyright)($|[._-])", basename(existing), ignore.case = TRUE)
    ]
    keep_paths <- unique(c(file.path(crate_path, c("Cargo.toml", ".cargo-checksum.json")), keep_license))
    lic_file_bytes <- NULL
    lic_file_dest <- NULL
    if (nzchar(lic_file) &&
        !grepl("^([\\\\/]|[A-Za-z]:)", lic_file) &&
        !grepl("(^|[\\\\/])\\.\\.([\\\\/]|$)", lic_file)) {
      cand <- file.path(crate_path, lic_file)
      if (file.exists(cand) && !dir.exists(cand) && !(cand %in% keep_paths)) {
        sz <- file.info(cand)$size
        if (!is.na(sz)) {
          lic_file_bytes <- readBin(cand, what = "raw", n = sz)
          lic_file_dest <- cand
        }
      }
    }
    to_remove <- existing[!(existing %in% keep_paths)]
    if (length(to_remove)) {
      unlink(to_remove, recursive = TRUE, force = TRUE, expand = FALSE)
    }
    if (!is.null(lic_file_bytes)) {
      dir.create(dirname(lic_file_dest), recursive = TRUE, showWarnings = FALSE)
      writeBin(lic_file_bytes, lic_file_dest)
    }

    stub_msg <- sprintf(
      'compile_error!("vendored crate \'%s %s\' was omitted because no build uses it");',
      nm, ver
    )
    for (rel in stub_targets) {
      target_file <- file.path(crate_path, rel)
      dir.create(dirname(target_file), recursive = TRUE, showWarnings = FALSE)
      writeLines(stub_msg, target_file, useBytes = TRUE)
    }
  } else {
    prune_dirs <- file.path(crate_path, c("tests", "benches", "examples", ".github"))
    pruned_any <- any(dir.exists(prune_dirs))
    unlink(prune_dirs[dir.exists(prune_dirs)], recursive = TRUE, expand = FALSE)

    if (pruned_any && file.exists(csum_path)) {
      if (has_jsonlite) {
        csum_obj <- jsonlite::fromJSON(csum_path, simplifyVector = FALSE)
        if (is.list(csum_obj$files) && length(csum_obj$files)) {
          keep_mask <- vapply(
            names(csum_obj$files),
            function(rel) file.exists(file.path(crate_path, rel)),
            logical(1L)
          )
          csum_obj$files <- csum_obj$files[keep_mask]
        }
        writeLines(jsonlite::toJSON(csum_obj, auto_unbox = TRUE), csum_path, useBytes = TRUE)
      } else {
        rewrite_empty_checksum(csum_path)
      }
    }
  }
}

used_after <- cargo_tree_pkgs(r_toml, offline = TRUE, vdir = vendor_dir, extra_features = extra_features)
if (!setequal(used_pkgs, used_after)) {
  only_before <- setdiff(used_pkgs, used_after)
  only_after <- setdiff(used_after, used_pkgs)
  stop(
    sprintf(
      "Offline cargo tree mismatch after stubbing (missing: [%s]; extra: [%s]).",
      paste(only_before, collapse = ", "),
      paste(only_after, collapse = ", ")
    ),
    call. = FALSE
  )
}

lic_summary <- sprintf("  * %s (%d crate(s))", names(license_counts), unlist(license_counts))
base_copyrights <- readLines(file.path(stage_pkg, "inst", "COPYRIGHTS"), warn = FALSE, encoding = "UTF-8")
copyrights_lines <- c(
  base_copyrights,
  "",
  "5. License distribution across bundled Rust crates (full list in inst/AUTHORS):",
  sort(lic_summary)
)

dir.create(file.path(stage_pkg, "inst"), showWarnings = FALSE)
writeLines(c("Authors of bundled Rust crates included in terrio:", "", entries), file.path(stage_pkg, "inst", "AUTHORS"), useBytes = TRUE)
writeLines(copyrights_lines, file.path(stage_pkg, "inst", "COPYRIGHTS"), useBytes = TRUE)
if (!isTRUE(file.copy(file.path(repo_root, "crates", "terrio", "NOTICE"), file.path(stage_pkg, "inst", "NOTICE.terrio"), overwrite = TRUE))) {
  stop("Failed to copy `crates/terrio/NOTICE` into `inst/NOTICE.terrio`.", call. = FALSE)
}
if (!isTRUE(file.copy(file.path(repo_root, "crates", "terrio-crs", "NOTICE"), file.path(stage_pkg, "inst", "NOTICE.terrio-crs"), overwrite = TRUE))) {
  stop("Failed to copy `crates/terrio-crs/NOTICE` into `inst/NOTICE.terrio-crs`.", call. = FALSE)
}

Sys.setenv(COPYFILE_DISABLE = "1")
if (!nzchar(Sys.getenv("XZ_OPT"))) {
  Sys.setenv(XZ_OPT = "-9e")
}
archive_path <- file.path(stage_rust, "vendor.tar.xz")
old_wd <- setwd(stage_rust)
tar_status <- system2("tar", c("--owner=0", "--group=0", "--numeric-owner", "-cJf", "vendor.tar.xz", "vendor", "engine"))
if (tar_status != 0L) {
  unlink("vendor.tar.xz", force = TRUE, expand = FALSE)
  tar_status <- system2("tar", c("-cJf", "vendor.tar.xz", "vendor", "engine"))
}
unlink(c("vendor", "engine"), recursive = TRUE, expand = FALSE)
setwd(old_wd)

if (tar_status != 0L || !file.exists(archive_path)) {
  stop("Failed to create staged vendor.tar.xz archive.", call. = FALSE)
}

if (no_build) {
  message(sprintf(
    "Staged standalone offline R package directory: %s (vendor.tar.xz = %.2f MiB across %d crates; %d stubbed).",
    stage_pkg,
    file.info(archive_path)$size / 1024^2,
    length(entries),
    stub_count
  ))
} else {
  r_bin <- file.path(R.home("bin"), "R")
  dir.create(out_raw, recursive = TRUE, showWarnings = FALSE)
  if (!dir.exists(out_raw)) {
    stop("Failed to create `--out-dir` directory: ", out_raw, call. = FALSE)
  }
  out_dir <- normalizePath(out_raw, winslash = "/", mustWork = TRUE)
  old_wd2 <- setwd(out_dir)
  build_status <- system2(r_bin, c("CMD", "build", "--no-manual", shQuote(stage_pkg)))
  setwd(old_wd2)
  if (build_status != 0L) {
    stop("R CMD build failed for staged standalone package.", call. = FALSE)
  }

  pkg_ver <- read.dcf(file.path(stage_pkg, "DESCRIPTION"), fields = "Version")[1L, 1L]
  tarball <- file.path(out_dir, sprintf("terrio_%s.tar.gz", pkg_ver))
  stage_note <- if (length(stage_arg)) sprintf("; staged directory: %s", stage_pkg) else ""
  message(sprintf(
    "Built standalone offline source tarball: %s (%.2f MiB; vendor.tar.xz = %.2f MiB across %d crates; %d stubbed%s).",
    tarball,
    file.info(tarball)$size / 1024^2,
    file.info(archive_path)$size / 1024^2,
    length(entries),
    stub_count,
    stage_note
  ))
}
