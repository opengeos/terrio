# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

if (requireNamespace("testthat", quietly = TRUE)) {
  library(testthat)
  library(terrio)
  test_check("terrio")
}
