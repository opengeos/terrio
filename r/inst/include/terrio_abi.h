/* SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
 * SPDX-License-Identifier: MIT
 */

#ifndef TERRIO_ABI_H
#define TERRIO_ABI_H

#include <stddef.h>
#include <stdint.h>
#include <R_ext/Rdynload.h>

#ifdef __cplusplus
extern "C" {
#endif

#define TERRIO_ABI_VERSION 1u

/*
 * Stable cross-package C callable vtable exported by R package `terrio`
 * (`LinkingTo: terrio`).
 *
 * Error strings written to `*err_out` are heap-allocated NUL-terminated UTF-8
 * C strings owned by `terrio` and MUST be released via `abi->string_free(*err_out)`.
 */
typedef struct {
  uint32_t abi_version; /* TERRIO_ABI_VERSION (1) */

  /* Open a multi-file or multi-band lazy raster stack (must share rows/cols). */
  void* (*stack_open)(const char* const* paths, size_t n_paths, char** err_out);

  /* Release a handle returned by `stack_open`. Safe on NULL. */
  void (*stack_free)(void* handle);

  /* Query dimensions, 6-element affine geotransform, and primary nodata value (NaN if unset). */
  void (*stack_dims)(
      const void* handle,
      size_t* rows,
      size_t* cols,
      size_t* bands,
      double gt_out[6],
      double* nodata);

  /*
   * Read `nrows` starting at `row_off` into `out_band_row_major` of length
   * `bands * nrows * cols` (band-major, row-major top-down). Masked-out pixels
   * become NaN; band `nodata` comparison applies only when no dataset validity
   * mask exists. Returns 0 on success, non-zero on error.
   */
  int (*stack_read_strip_f32)(
      void* handle,
      size_t row_off,
      size_t nrows,
      float* out_band_row_major,
      char** err_out);

  /*
   * Write a float32 GeoTIFF (`bands * rows * cols`, band-major, row-major top-down).
   * `wkt` may be NULL or empty. Returns 0 on success, non-zero on error.
   */
  int (*stack_write_geotiff_f32)(
      const char* path,
      size_t rows,
      size_t cols,
      size_t bands,
      const double gt[6],
      const char* wkt,
      float nodata,
      const float* data,
      char** err_out);

  /*
   * Transform `n` coordinates `(x[i], y[i])` in place from `src_crs` to `dst_crs`
   * (accepts EPSG:XXXX, WKT, PROJ, or PROJJSON). Unprojectable points become NaN.
   * Returns 0 on success, non-zero on error.
   */
  int (*transform_xy)(
      const char* src_crs,
      const char* dst_crs,
      size_t n,
      double* x,
      double* y,
      char** err_out);

  /* Free an error string returned through `err_out`. Safe on NULL. */
  void (*string_free)(char* s);
} terrio_abi_v1_t;

typedef const terrio_abi_v1_t* (*terrio_get_abi_v1_fn)(void);

static inline const terrio_abi_v1_t* terrio_abi_v1(void) {
  terrio_get_abi_v1_fn fn =
      (terrio_get_abi_v1_fn)R_GetCCallable("terrio", "terrio_abi_v1");
  return fn ? fn() : NULL;
}

#ifdef __cplusplus
}
#endif

#endif /* TERRIO_ABI_H */
