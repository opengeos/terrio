# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

.with_commit_rename_failure <- function(expr) {
  # Intercept only the staged-output -> destination rename inside commit_staged()
  # by placing a non-empty directory at the final destination right before rename().
  tracer <- quote({
    if (any(grepl("\\.terrio_stage_", from, perl = TRUE)) && length(to) >= 1L) {
      blocker <- to[[length(to)]]
      if (!file.exists(blocker) && !dir.exists(blocker)) {
        dir.create(blocker, recursive = TRUE, showWarnings = FALSE)
        writeLines("block", file.path(blocker, "hold.txt"))
      }
    }
  })
  suppressMessages(base::trace(base::file.rename, tracer = tracer, print = FALSE))
  on.exit(suppressMessages(base::untrace(base::file.rename)), add = TRUE)
  force(expr)
}

test_that("staged raster overwrite restores original file and sidecars when commit fails", {
  d <- tempfile("terrio_rollback_rast_")
  dir.create(d)
  on.exit(unlink(d, recursive = TRUE), add = TRUE)

  tif <- file.path(d, "dem.tif")
  sidecar <- paste0(tif, ".aux.xml")
  orig <- tr_raster(matrix(1:16, 4, 4, byrow = TRUE),
                    ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:4326")
  tr_write(orig, tif)
  writeLines("<PAMDataset>orig</PAMDataset>", sidecar)

  replacement <- tr_raster(matrix(101:116, 4, 4, byrow = TRUE),
                           ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 4), crs = "EPSG:4326")
  expect_error(
    suppressWarnings(.with_commit_rename_failure(tr_write(replacement, tif, overwrite = TRUE))),
    "original target restored"
  )

  expect_true(file.exists(tif))
  expect_false(dir.exists(tif))
  expect_identical(readLines(sidecar), "<PAMDataset>orig</PAMDataset>")
  expect_equal(as.numeric(tr_read(tr_raster(tif))), as.numeric(tr_read(orig)))
  expect_identical(list.files(d, pattern = "^\\.terrio_stage_", all.files = TRUE), character(0))
  bak_dirs <- list.files(d, pattern = "^\\.terrio_bak_", all.files = TRUE, full.names = TRUE)
  expect_identical(unlist(lapply(bak_dirs, list.files, recursive = TRUE, all.files = TRUE)), character(0))
})

test_that("staged shapefile overwrite rolls back partial moves and restores all sidecars", {
  d <- tempfile("terrio_rollback_shp_")
  dir.create(d)
  on.exit(unlink(d, recursive = TRUE), add = TRUE)

  shp <- file.path(d, "pts.shp")
  orig <- tr_vector(
    data.frame(x = c(1, 2), y = c(3, 4), label = c("a", "b")),
    crs = "EPSG:4326"
  )
  tr_write(orig, shp)
  sidecars <- file.path(d, paste0("pts.", c("shp", "shx", "dbf", "prj")))
  expect_true(all(file.exists(sidecars)))

  replacement <- tr_vector(
    data.frame(x = 10:14, y = 20:24, label = letters[1:5]),
    crs = "EPSG:4326"
  )
  expect_error(
    suppressWarnings(.with_commit_rename_failure(tr_write(replacement, shp, overwrite = TRUE))),
    "original target restored"
  )

  expect_true(all(file.exists(sidecars)))
  reopened <- tr_vector(shp)
  expect_identical(dim(reopened), c(2L, 1L))
  expect_identical(as.data.frame(reopened)$label, c("a", "b"))
  expect_identical(list.files(d, pattern = "^\\.terrio_stage_", all.files = TRUE), character(0))
  bak_dirs <- list.files(d, pattern = "^\\.terrio_bak_", all.files = TRUE, full.names = TRUE)
  expect_identical(unlist(lapply(bak_dirs, list.files, recursive = TRUE, all.files = TRUE)), character(0))
})
