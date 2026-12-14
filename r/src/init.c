
// clang-format sorts includes unless SortIncludes: Never. However, the ordering
// does matter here. So, we need to disable clang-format for safety.

// clang-format off
#include <stdint.h>
#include <Rinternals.h>
#include <R_ext/Parse.h>
// clang-format on

#include "rust/api.h"

static uintptr_t TAGGED_POINTER_MASK = (uintptr_t)1;

SEXP handle_result(SEXP res_) {
    uintptr_t res = (uintptr_t)res_;

    // An error is indicated by tag.
    if ((res & TAGGED_POINTER_MASK) == 1) {
        // Remove tag
        SEXP res_aligned = (SEXP)(res & ~TAGGED_POINTER_MASK);

        // Currently, there are two types of error cases:
        //
        //   1. Error from Rust code
        //   2. Error from R's C API, which is caught by R_UnwindProtect()
        //
        if (TYPEOF(res_aligned) == CHARSXP) {
            // In case 1, the result is an error message that can be passed to
            // Rf_errorcall() directly.
            Rf_errorcall(R_NilValue, "%s", CHAR(res_aligned));
        } else {
            // In case 2, the result is the token to restart the
            // cleanup process on R's side.
            R_ContinueUnwind(res_aligned);
        }
    }

    return (SEXP)res;
}

SEXP savvy_terrio_init_hook__impl(DllInfo* c_arg___dll) {
    SEXP res = savvy_terrio_init_hook__ffi(c_arg___dll);
    return handle_result(res);
}

SEXP savvy_tr_abi_self_test_impl__impl(SEXP c_arg__tmp_tif) {
    SEXP res = savvy_tr_abi_self_test_impl__ffi(c_arg__tmp_tif);
    return handle_result(res);
}

SEXP savvy_tr_alloc_arrow_stream_impl__impl(void) {
    SEXP res = savvy_tr_alloc_arrow_stream_impl__ffi();
    return handle_result(res);
}

SEXP savvy_tr_base64_encode_impl__impl(SEXP c_arg__raw) {
    SEXP res = savvy_tr_base64_encode_impl__ffi(c_arg__raw);
    return handle_result(res);
}

SEXP savvy_tr_contour_impl__impl(SEXP c_arg__r, SEXP c_arg__interval, SEXP c_arg__has_interval, SEXP c_arg__levels, SEXP c_arg__offset, SEXP c_arg__band, SEXP c_arg__polygons, SEXP c_arg__field_name) {
    SEXP res = savvy_tr_contour_impl__ffi(c_arg__r, c_arg__interval, c_arg__has_interval, c_arg__levels, c_arg__offset, c_arg__band, c_arg__polygons, c_arg__field_name);
    return handle_result(res);
}

SEXP savvy_tr_crop_bbox_impl__impl(SEXP c_arg__r, SEXP c_arg__ext, SEXP c_arg__snap) {
    SEXP res = savvy_tr_crop_bbox_impl__ffi(c_arg__r, c_arg__ext, c_arg__snap);
    return handle_result(res);
}

SEXP savvy_tr_crop_vect_impl__impl(SEXP c_arg__r, SEXP c_arg__v, SEXP c_arg__mask, SEXP c_arg__touches) {
    SEXP res = savvy_tr_crop_vect_impl__ffi(c_arg__r, c_arg__v, c_arg__mask, c_arg__touches);
    return handle_result(res);
}

SEXP savvy_tr_dem_impl__impl(SEXP c_arg__r, SEXP c_arg__mode, SEXP c_arg__band, SEXP c_arg__z_factor, SEXP c_arg__scale, SEXP c_arg__has_scale, SEXP c_arg__azimuth, SEXP c_arg__altitude, SEXP c_arg__alg, SEXP c_arg__slope_percent, SEXP c_arg__compute_edges) {
    SEXP res = savvy_tr_dem_impl__ffi(c_arg__r, c_arg__mode, c_arg__band, c_arg__z_factor, c_arg__scale, c_arg__has_scale, c_arg__azimuth, c_arg__altitude, c_arg__alg, c_arg__slope_percent, c_arg__compute_edges);
    return handle_result(res);
}

SEXP savvy_tr_detect_bytes_kind_impl__impl(SEXP c_arg__raw, SEXP c_arg__name) {
    SEXP res = savvy_tr_detect_bytes_kind_impl__ffi(c_arg__raw, c_arg__name);
    return handle_result(res);
}

SEXP savvy_tr_drivers_impl__impl(SEXP c_arg__available_only) {
    SEXP res = savvy_tr_drivers_impl__ffi(c_arg__available_only);
    return handle_result(res);
}

SEXP savvy_tr_etag_validator_impl__impl(SEXP c_arg__raw) {
    SEXP res = savvy_tr_etag_validator_impl__ffi(c_arg__raw);
    return handle_result(res);
}

SEXP savvy_tr_geoparquet_meta_build_impl__impl(SEXP c_arg__v, SEXP c_arg__geom_col, SEXP c_arg__bbox_col) {
    SEXP res = savvy_tr_geoparquet_meta_build_impl__ffi(c_arg__v, c_arg__geom_col, c_arg__bbox_col);
    return handle_result(res);
}

SEXP savvy_tr_geoparquet_meta_parse_impl__impl(SEXP c_arg__geo_json) {
    SEXP res = savvy_tr_geoparquet_meta_parse_impl__ffi(c_arg__geo_json);
    return handle_result(res);
}

SEXP savvy_tr_info_path_impl__impl(SEXP c_arg__path, SEXP c_arg__stats) {
    SEXP res = savvy_tr_info_path_impl__ffi(c_arg__path, c_arg__stats);
    return handle_result(res);
}

SEXP savvy_tr_is_null_xptr_impl__impl(SEXP c_arg__xptr) {
    SEXP res = savvy_tr_is_null_xptr_impl__ffi(c_arg__xptr);
    return handle_result(res);
}

SEXP savvy_tr_list_layers_impl__impl(SEXP c_arg__path) {
    SEXP res = savvy_tr_list_layers_impl__ffi(c_arg__path);
    return handle_result(res);
}

SEXP savvy_tr_move_arrow_stream_impl__impl(SEXP c_arg__src_xptr, SEXP c_arg__dst_xptr) {
    SEXP res = savvy_tr_move_arrow_stream_impl__ffi(c_arg__src_xptr, c_arg__dst_xptr);
    return handle_result(res);
}

SEXP savvy_tr_parse_crs_impl__impl(SEXP c_arg__crs) {
    SEXP res = savvy_tr_parse_crs_impl__ffi(c_arg__crs);
    return handle_result(res);
}

SEXP savvy_tr_project_xy_impl__impl(SEXP c_arg__x, SEXP c_arg__y, SEXP c_arg__from_crs, SEXP c_arg__to_crs) {
    SEXP res = savvy_tr_project_xy_impl__ffi(c_arg__x, c_arg__y, c_arg__from_crs, c_arg__to_crs);
    return handle_result(res);
}

SEXP savvy_tr_rasterize_impl__impl(SEXP c_arg__v, SEXP c_arg__template, SEXP c_arg__field, SEXP c_arg__burn, SEXP c_arg__init, SEXP c_arg__has_init, SEXP c_arg__nodata, SEXP c_arg__has_nodata, SEXP c_arg__touches, SEXP c_arg__add, SEXP c_arg__update) {
    SEXP res = savvy_tr_rasterize_impl__ffi(c_arg__v, c_arg__template, c_arg__field, c_arg__burn, c_arg__init, c_arg__has_init, c_arg__nodata, c_arg__has_nodata, c_arg__touches, c_arg__add, c_arg__update);
    return handle_result(res);
}

SEXP savvy_tr_sample_impl__impl(SEXP c_arg__r, SEXP c_arg__x, SEXP c_arg__y, SEXP c_arg__crs, SEXP c_arg__method, SEXP c_arg__bands, SEXP c_arg__overview, SEXP c_arg__unscale) {
    SEXP res = savvy_tr_sample_impl__ffi(c_arg__r, c_arg__x, c_arg__y, c_arg__crs, c_arg__method, c_arg__bands, c_arg__overview, c_arg__unscale);
    return handle_result(res);
}

SEXP savvy_tr_threads_impl__impl(SEXP c_arg__n) {
    SEXP res = savvy_tr_threads_impl__ffi(c_arg__n);
    return handle_result(res);
}

SEXP savvy_tr_validate_cog_bytes_impl__impl(SEXP c_arg__raw, SEXP c_arg__strict, SEXP c_arg__profile) {
    SEXP res = savvy_tr_validate_cog_bytes_impl__ffi(c_arg__raw, c_arg__strict, c_arg__profile);
    return handle_result(res);
}

SEXP savvy_tr_validate_cog_path_impl__impl(SEXP c_arg__path, SEXP c_arg__strict, SEXP c_arg__profile) {
    SEXP res = savvy_tr_validate_cog_path_impl__ffi(c_arg__path, c_arg__strict, c_arg__profile);
    return handle_result(res);
}

SEXP savvy_tr_vect_choose_geom_col_impl__impl(SEXP c_arg__v) {
    SEXP res = savvy_tr_vect_choose_geom_col_impl__ffi(c_arg__v);
    return handle_result(res);
}

SEXP savvy_tr_vect_export_arrow_stream_impl__impl(SEXP c_arg__v, SEXP c_arg__stream_xptr, SEXP c_arg__batch_size, SEXP c_arg__include_bbox, SEXP c_arg__bbox_col_name) {
    SEXP res = savvy_tr_vect_export_arrow_stream_impl__ffi(c_arg__v, c_arg__stream_xptr, c_arg__batch_size, c_arg__include_bbox, c_arg__bbox_col_name);
    return handle_result(res);
}

SEXP savvy_tr_vect_import_arrow_stream_impl__impl(SEXP c_arg__stream_xptr, SEXP c_arg__geom_col_hint, SEXP c_arg__crs_override, SEXP c_arg__bbox_filter, SEXP c_arg__drop_cols, SEXP c_arg__strict_unsupported, SEXP c_arg__layer_name) {
    SEXP res = savvy_tr_vect_import_arrow_stream_impl__ffi(c_arg__stream_xptr, c_arg__geom_col_hint, c_arg__crs_override, c_arg__bbox_filter, c_arg__drop_cols, c_arg__strict_unsupported, c_arg__layer_name);
    return handle_result(res);
}

SEXP savvy_tr_version_impl__impl(void) {
    SEXP res = savvy_tr_version_impl__ffi();
    return handle_result(res);
}

SEXP savvy_tr_warp_impl__impl(SEXP c_arg__r, SEXP c_arg__dst_crs, SEXP c_arg__src_crs, SEXP c_arg__res, SEXP c_arg__extent, SEXP c_arg__size, SEXP c_arg__method, SEXP c_arg__tap) {
    SEXP res = savvy_tr_warp_impl__ffi(c_arg__r, c_arg__dst_crs, c_arg__src_crs, c_arg__res, c_arg__extent, c_arg__size, c_arg__method, c_arg__tap);
    return handle_result(res);
}

SEXP savvy_tr_zonal_impl__impl(SEXP c_arg__r, SEXP c_arg__zones, SEXP c_arg__stats, SEXP c_arg__fractional, SEXP c_arg__touches) {
    SEXP res = savvy_tr_zonal_impl__ffi(c_arg__r, c_arg__zones, c_arg__stats, c_arg__fractional, c_arg__touches);
    return handle_result(res);
}

SEXP savvy_tr_zonal_weighted_impl__impl(SEXP c_arg__r, SEXP c_arg__zones, SEXP c_arg__weight_rast, SEXP c_arg__stats, SEXP c_arg__fractional, SEXP c_arg__touches) {
    SEXP res = savvy_tr_zonal_weighted_impl__ffi(c_arg__r, c_arg__zones, c_arg__weight_rast, c_arg__stats, c_arg__fractional, c_arg__touches);
    return handle_result(res);
}

SEXP savvy_TrCube_active_array__impl(SEXP self__) {
    SEXP res = savvy_TrCube_active_array__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrCube_array_paths__impl(SEXP self__) {
    SEXP res = savvy_TrCube_array_paths__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrCube_attributes_json__impl(SEXP self__) {
    SEXP res = savvy_TrCube_attributes_json__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrCube_data_type__impl(SEXP self__) {
    SEXP res = savvy_TrCube_data_type__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrCube_dim_names__impl(SEXP self__) {
    SEXP res = savvy_TrCube_dim_names__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrCube_driver_name__impl(SEXP self__) {
    SEXP res = savvy_TrCube_driver_name__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrCube_isel_axis_pos__impl(SEXP self__, SEXP c_arg__axis_0based, SEXP c_arg__index_0based) {
    SEXP res = savvy_TrCube_isel_axis_pos__ffi(self__, c_arg__axis_0based, c_arg__index_0based);
    return handle_result(res);
}

SEXP savvy_TrCube_isel_dim__impl(SEXP self__, SEXP c_arg__dimension, SEXP c_arg__index_0based) {
    SEXP res = savvy_TrCube_isel_dim__ffi(self__, c_arg__dimension, c_arg__index_0based);
    return handle_result(res);
}

SEXP savvy_TrCube_open_path__impl(SEXP c_arg__path, SEXP c_arg__array) {
    SEXP res = savvy_TrCube_open_path__ffi(c_arg__path, c_arg__array);
    return handle_result(res);
}

SEXP savvy_TrCube_read_buffer__impl(SEXP self__) {
    SEXP res = savvy_TrCube_read_buffer__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrCube_select_array__impl(SEXP self__, SEXP c_arg__array) {
    SEXP res = savvy_TrCube_select_array__ffi(self__, c_arg__array);
    return handle_result(res);
}

SEXP savvy_TrCube_shape__impl(SEXP self__) {
    SEXP res = savvy_TrCube_shape__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrCube_slice_axis_pos__impl(SEXP self__, SEXP c_arg__axis_0based, SEXP c_arg__start_0based, SEXP c_arg__count, SEXP c_arg__step) {
    SEXP res = savvy_TrCube_slice_axis_pos__ffi(self__, c_arg__axis_0based, c_arg__start_0based, c_arg__count, c_arg__step);
    return handle_result(res);
}

SEXP savvy_TrCube_slice_dim__impl(SEXP self__, SEXP c_arg__dimension, SEXP c_arg__start_0based, SEXP c_arg__count, SEXP c_arg__step) {
    SEXP res = savvy_TrCube_slice_dim__ffi(self__, c_arg__dimension, c_arg__start_0based, c_arg__count, c_arg__step);
    return handle_result(res);
}

SEXP savvy_TrCube_transpose__impl(SEXP self__, SEXP c_arg__perm_0based) {
    SEXP res = savvy_TrCube_transpose__ffi(self__, c_arg__perm_0based);
    return handle_result(res);
}

SEXP savvy_TrCube_write_zarr__impl(SEXP self__, SEXP c_arg__path) {
    SEXP res = savvy_TrCube_write_zarr__ffi(self__, c_arg__path);
    return handle_result(res);
}

SEXP savvy_TrRast_band_names__impl(SEXP self__) {
    SEXP res = savvy_TrRast_band_names__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrRast_crs_info__impl(SEXP self__) {
    SEXP res = savvy_TrRast_crs_info__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrRast_data_type__impl(SEXP self__) {
    SEXP res = savvy_TrRast_data_type__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrRast_dims__impl(SEXP self__) {
    SEXP res = savvy_TrRast_dims__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrRast_driver_name__impl(SEXP self__) {
    SEXP res = savvy_TrRast_driver_name__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrRast_extent__impl(SEXP self__) {
    SEXP res = savvy_TrRast_extent__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrRast_from_sparse__impl(SEXP c_arg__sparse) {
    SEXP res = savvy_TrRast_from_sparse__ffi(c_arg__sparse);
    return handle_result(res);
}

SEXP savvy_TrRast_from_values__impl(SEXP c_arg__values, SEXP c_arg__rows, SEXP c_arg__cols, SEXP c_arg__bands, SEXP c_arg__gt, SEXP c_arg__crs, SEXP c_arg__has_nodata, SEXP c_arg__nodata, SEXP c_arg__names, SEXP c_arg__data_type) {
    SEXP res = savvy_TrRast_from_values__ffi(c_arg__values, c_arg__rows, c_arg__cols, c_arg__bands, c_arg__gt, c_arg__crs, c_arg__has_nodata, c_arg__nodata, c_arg__names, c_arg__data_type);
    return handle_result(res);
}

SEXP savvy_TrRast_from_zarr_objects__impl(SEXP c_arg__objs, SEXP c_arg__name, SEXP c_arg__key) {
    SEXP res = savvy_TrRast_from_zarr_objects__ffi(c_arg__objs, c_arg__name, c_arg__key);
    return handle_result(res);
}

SEXP savvy_TrRast_geo_transform__impl(SEXP self__) {
    SEXP res = savvy_TrRast_geo_transform__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrRast_info_json__impl(SEXP self__, SEXP c_arg__stats) {
    SEXP res = savvy_TrRast_info_json__ffi(self__, c_arg__stats);
    return handle_result(res);
}

SEXP savvy_TrRast_is_lazy__impl(SEXP self__) {
    SEXP res = savvy_TrRast_is_lazy__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrRast_nodata__impl(SEXP self__) {
    SEXP res = savvy_TrRast_nodata__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrRast_open_bytes__impl(SEXP c_arg__raw, SEXP c_arg__name, SEXP c_arg__lazy) {
    SEXP res = savvy_TrRast_open_bytes__ffi(c_arg__raw, c_arg__name, c_arg__lazy);
    return handle_result(res);
}

SEXP savvy_TrRast_open_path__impl(SEXP c_arg__path, SEXP c_arg__lazy) {
    SEXP res = savvy_TrRast_open_path__ffi(c_arg__path, c_arg__lazy);
    return handle_result(res);
}

SEXP savvy_TrRast_overviews__impl(SEXP self__) {
    SEXP res = savvy_TrRast_overviews__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrRast_read_resampled__impl(SEXP self__, SEXP c_arg__out_width, SEXP c_arg__out_height, SEXP c_arg__method, SEXP c_arg__bands) {
    SEXP res = savvy_TrRast_read_resampled__ffi(self__, c_arg__out_width, c_arg__out_height, c_arg__method, c_arg__bands);
    return handle_result(res);
}

SEXP savvy_TrRast_read_window__impl(SEXP self__, SEXP c_arg__col_off, SEXP c_arg__row_off, SEXP c_arg__width, SEXP c_arg__height, SEXP c_arg__bands, SEXP c_arg__overview, SEXP c_arg__unscale) {
    SEXP res = savvy_TrRast_read_window__ffi(self__, c_arg__col_off, c_arg__row_off, c_arg__width, c_arg__height, c_arg__bands, c_arg__overview, c_arg__unscale);
    return handle_result(res);
}

SEXP savvy_TrRast_res__impl(SEXP self__) {
    SEXP res = savvy_TrRast_res__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrRast_source_path__impl(SEXP self__) {
    SEXP res = savvy_TrRast_source_path__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrRast_values__impl(SEXP self__, SEXP c_arg__unscale) {
    SEXP res = savvy_TrRast_values__ffi(self__, c_arg__unscale);
    return handle_result(res);
}

SEXP savvy_TrRast_with_band_names__impl(SEXP self__, SEXP c_arg__names) {
    SEXP res = savvy_TrRast_with_band_names__ffi(self__, c_arg__names);
    return handle_result(res);
}

SEXP savvy_TrRast_with_crs__impl(SEXP self__, SEXP c_arg__crs) {
    SEXP res = savvy_TrRast_with_crs__ffi(self__, c_arg__crs);
    return handle_result(res);
}

SEXP savvy_TrRast_write_bytes__impl(SEXP self__, SEXP c_arg__name, SEXP c_arg__driver, SEXP c_arg__compress, SEXP c_arg__cog, SEXP c_arg__tile_size, SEXP c_arg__overviews, SEXP c_arg__co_keys, SEXP c_arg__co_vals) {
    SEXP res = savvy_TrRast_write_bytes__ffi(self__, c_arg__name, c_arg__driver, c_arg__compress, c_arg__cog, c_arg__tile_size, c_arg__overviews, c_arg__co_keys, c_arg__co_vals);
    return handle_result(res);
}

SEXP savvy_TrRast_write_path__impl(SEXP self__, SEXP c_arg__path, SEXP c_arg__driver, SEXP c_arg__compress, SEXP c_arg__cog, SEXP c_arg__tile_size, SEXP c_arg__overviews, SEXP c_arg__co_keys, SEXP c_arg__co_vals) {
    SEXP res = savvy_TrRast_write_path__ffi(self__, c_arg__path, c_arg__driver, c_arg__compress, c_arg__cog, c_arg__tile_size, c_arg__overviews, c_arg__co_keys, c_arg__co_vals);
    return handle_result(res);
}

SEXP savvy_TrSparse_has_missing__impl(SEXP self__) {
    SEXP res = savvy_TrSparse_has_missing__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrSparse_insert__impl(SEXP self__, SEXP c_arg__offset, SEXP c_arg__data) {
    SEXP res = savvy_TrSparse_insert__ffi(self__, c_arg__offset, c_arg__data);
    return handle_result(res);
}

SEXP savvy_TrSparse_len_bytes__impl(SEXP self__) {
    SEXP res = savvy_TrSparse_len_bytes__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrSparse_missing_ranges__impl(SEXP self__) {
    SEXP res = savvy_TrSparse_missing_ranges__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrSparse_new__impl(SEXP c_arg__len_bytes, SEXP c_arg__block_size) {
    SEXP res = savvy_TrSparse_new__ffi(c_arg__len_bytes, c_arg__block_size);
    return handle_result(res);
}

SEXP savvy_TrSparse_stats__impl(SEXP self__) {
    SEXP res = savvy_TrSparse_stats__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrSparse_trim__impl(SEXP self__, SEXP c_arg__max_bytes) {
    SEXP res = savvy_TrSparse_trim__ffi(self__, c_arg__max_bytes);
    return handle_result(res);
}

SEXP savvy_TrSparseObjects_has_missing__impl(SEXP self__) {
    SEXP res = savvy_TrSparseObjects_has_missing__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrSparseObjects_insert__impl(SEXP self__, SEXP c_arg__key, SEXP c_arg__kind, SEXP c_arg__offset, SEXP c_arg__length, SEXP c_arg__data) {
    SEXP res = savvy_TrSparseObjects_insert__ffi(self__, c_arg__key, c_arg__kind, c_arg__offset, c_arg__length, c_arg__data);
    return handle_result(res);
}

SEXP savvy_TrSparseObjects_insert_missing__impl(SEXP self__, SEXP c_arg__key, SEXP c_arg__kind, SEXP c_arg__offset, SEXP c_arg__length) {
    SEXP res = savvy_TrSparseObjects_insert_missing__ffi(self__, c_arg__key, c_arg__kind, c_arg__offset, c_arg__length);
    return handle_result(res);
}

SEXP savvy_TrSparseObjects_missing_requests__impl(SEXP self__) {
    SEXP res = savvy_TrSparseObjects_missing_requests__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrSparseObjects_new__impl(void) {
    SEXP res = savvy_TrSparseObjects_new__ffi();
    return handle_result(res);
}

SEXP savvy_TrTiles_from_bytes__impl(SEXP c_arg__raw) {
    SEXP res = savvy_TrTiles_from_bytes__ffi(c_arg__raw);
    return handle_result(res);
}

SEXP savvy_TrTiles_from_sparse__impl(SEXP c_arg__sparse) {
    SEXP res = savvy_TrTiles_from_sparse__ffi(c_arg__sparse);
    return handle_result(res);
}

SEXP savvy_TrTiles_info__impl(SEXP self__) {
    SEXP res = savvy_TrTiles_info__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrTiles_open_path__impl(SEXP c_arg__path) {
    SEXP res = savvy_TrTiles_open_path__ffi(c_arg__path);
    return handle_result(res);
}

SEXP savvy_TrTiles_tile__impl(SEXP self__, SEXP c_arg__z, SEXP c_arg__x, SEXP c_arg__y) {
    SEXP res = savvy_TrTiles_tile__ffi(self__, c_arg__z, c_arg__x, c_arg__y);
    return handle_result(res);
}

SEXP savvy_TrVect_active_layer_name__impl(SEXP self__) {
    SEXP res = savvy_TrVect_active_layer_name__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrVect_attributes_df__impl(SEXP self__) {
    SEXP res = savvy_TrVect_attributes_df__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrVect_crs_info__impl(SEXP self__) {
    SEXP res = savvy_TrVect_crs_info__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrVect_dims__impl(SEXP self__) {
    SEXP res = savvy_TrVect_dims__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrVect_driver_name__impl(SEXP self__) {
    SEXP res = savvy_TrVect_driver_name__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrVect_extent__impl(SEXP self__) {
    SEXP res = savvy_TrVect_extent__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrVect_field_names__impl(SEXP self__) {
    SEXP res = savvy_TrVect_field_names__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrVect_from_flatgeobuf_sparse__impl(SEXP c_arg__sparse, SEXP c_arg__name, SEXP c_arg__bbox) {
    SEXP res = savvy_TrVect_from_flatgeobuf_sparse__ffi(c_arg__sparse, c_arg__name, c_arg__bbox);
    return handle_result(res);
}

SEXP savvy_TrVect_from_text__impl(SEXP c_arg__text, SEXP c_arg__name, SEXP c_arg__crs) {
    SEXP res = savvy_TrVect_from_text__ffi(c_arg__text, c_arg__name, c_arg__crs);
    return handle_result(res);
}

SEXP savvy_TrVect_from_wkb__impl(SEXP c_arg__wkb_list, SEXP c_arg__col_names, SEXP c_arg__col_types, SEXP c_arg__cols_list, SEXP c_arg__crs, SEXP c_arg__layer_name) {
    SEXP res = savvy_TrVect_from_wkb__ffi(c_arg__wkb_list, c_arg__col_names, c_arg__col_types, c_arg__cols_list, c_arg__crs, c_arg__layer_name);
    return handle_result(res);
}

SEXP savvy_TrVect_geom_type__impl(SEXP self__) {
    SEXP res = savvy_TrVect_geom_type__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrVect_info_json__impl(SEXP self__) {
    SEXP res = savvy_TrVect_info_json__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrVect_layer_names__impl(SEXP self__) {
    SEXP res = savvy_TrVect_layer_names__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrVect_open_bytes__impl(SEXP c_arg__raw, SEXP c_arg__name, SEXP c_arg__layer, SEXP c_arg__bbox, SEXP c_arg__skip, SEXP c_arg__max_features) {
    SEXP res = savvy_TrVect_open_bytes__ffi(c_arg__raw, c_arg__name, c_arg__layer, c_arg__bbox, c_arg__skip, c_arg__max_features);
    return handle_result(res);
}

SEXP savvy_TrVect_open_path__impl(SEXP c_arg__path, SEXP c_arg__layer, SEXP c_arg__bbox, SEXP c_arg__skip, SEXP c_arg__max_features) {
    SEXP res = savvy_TrVect_open_path__ffi(c_arg__path, c_arg__layer, c_arg__bbox, c_arg__skip, c_arg__max_features);
    return handle_result(res);
}

SEXP savvy_TrVect_point_xy__impl(SEXP self__) {
    SEXP res = savvy_TrVect_point_xy__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrVect_reproject__impl(SEXP self__, SEXP c_arg__target_crs) {
    SEXP res = savvy_TrVect_reproject__ffi(self__, c_arg__target_crs);
    return handle_result(res);
}

SEXP savvy_TrVect_source_path__impl(SEXP self__) {
    SEXP res = savvy_TrVect_source_path__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrVect_subset_rows__impl(SEXP self__, SEXP c_arg__indices_1based) {
    SEXP res = savvy_TrVect_subset_rows__ffi(self__, c_arg__indices_1based);
    return handle_result(res);
}

SEXP savvy_TrVect_with_active_layer__impl(SEXP self__, SEXP c_arg__layer) {
    SEXP res = savvy_TrVect_with_active_layer__ffi(self__, c_arg__layer);
    return handle_result(res);
}

SEXP savvy_TrVect_with_crs__impl(SEXP self__, SEXP c_arg__crs) {
    SEXP res = savvy_TrVect_with_crs__ffi(self__, c_arg__crs);
    return handle_result(res);
}

SEXP savvy_TrVect_wkb_list__impl(SEXP self__) {
    SEXP res = savvy_TrVect_wkb_list__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrVect_wkt_vec__impl(SEXP self__) {
    SEXP res = savvy_TrVect_wkt_vec__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrVect_write_bytes__impl(SEXP self__, SEXP c_arg__name, SEXP c_arg__driver) {
    SEXP res = savvy_TrVect_write_bytes__ffi(self__, c_arg__name, c_arg__driver);
    return handle_result(res);
}

SEXP savvy_TrVect_write_path__impl(SEXP self__, SEXP c_arg__path, SEXP c_arg__driver, SEXP c_arg__co_keys, SEXP c_arg__co_vals, SEXP c_arg__all_layers) {
    SEXP res = savvy_TrVect_write_path__ffi(self__, c_arg__path, c_arg__driver, c_arg__co_keys, c_arg__co_vals, c_arg__all_layers);
    return handle_result(res);
}


static const R_CallMethodDef CallEntries[] = {
    {"savvy_tr_abi_self_test_impl__impl", (DL_FUNC) &savvy_tr_abi_self_test_impl__impl, 1},
    {"savvy_tr_alloc_arrow_stream_impl__impl", (DL_FUNC) &savvy_tr_alloc_arrow_stream_impl__impl, 0},
    {"savvy_tr_base64_encode_impl__impl", (DL_FUNC) &savvy_tr_base64_encode_impl__impl, 1},
    {"savvy_tr_contour_impl__impl", (DL_FUNC) &savvy_tr_contour_impl__impl, 8},
    {"savvy_tr_crop_bbox_impl__impl", (DL_FUNC) &savvy_tr_crop_bbox_impl__impl, 3},
    {"savvy_tr_crop_vect_impl__impl", (DL_FUNC) &savvy_tr_crop_vect_impl__impl, 4},
    {"savvy_tr_dem_impl__impl", (DL_FUNC) &savvy_tr_dem_impl__impl, 11},
    {"savvy_tr_detect_bytes_kind_impl__impl", (DL_FUNC) &savvy_tr_detect_bytes_kind_impl__impl, 2},
    {"savvy_tr_drivers_impl__impl", (DL_FUNC) &savvy_tr_drivers_impl__impl, 1},
    {"savvy_tr_etag_validator_impl__impl", (DL_FUNC) &savvy_tr_etag_validator_impl__impl, 1},
    {"savvy_tr_geoparquet_meta_build_impl__impl", (DL_FUNC) &savvy_tr_geoparquet_meta_build_impl__impl, 3},
    {"savvy_tr_geoparquet_meta_parse_impl__impl", (DL_FUNC) &savvy_tr_geoparquet_meta_parse_impl__impl, 1},
    {"savvy_tr_info_path_impl__impl", (DL_FUNC) &savvy_tr_info_path_impl__impl, 2},
    {"savvy_tr_is_null_xptr_impl__impl", (DL_FUNC) &savvy_tr_is_null_xptr_impl__impl, 1},
    {"savvy_tr_list_layers_impl__impl", (DL_FUNC) &savvy_tr_list_layers_impl__impl, 1},
    {"savvy_tr_move_arrow_stream_impl__impl", (DL_FUNC) &savvy_tr_move_arrow_stream_impl__impl, 2},
    {"savvy_tr_parse_crs_impl__impl", (DL_FUNC) &savvy_tr_parse_crs_impl__impl, 1},
    {"savvy_tr_project_xy_impl__impl", (DL_FUNC) &savvy_tr_project_xy_impl__impl, 4},
    {"savvy_tr_rasterize_impl__impl", (DL_FUNC) &savvy_tr_rasterize_impl__impl, 11},
    {"savvy_tr_sample_impl__impl", (DL_FUNC) &savvy_tr_sample_impl__impl, 8},
    {"savvy_tr_threads_impl__impl", (DL_FUNC) &savvy_tr_threads_impl__impl, 1},
    {"savvy_tr_validate_cog_bytes_impl__impl", (DL_FUNC) &savvy_tr_validate_cog_bytes_impl__impl, 3},
    {"savvy_tr_validate_cog_path_impl__impl", (DL_FUNC) &savvy_tr_validate_cog_path_impl__impl, 3},
    {"savvy_tr_vect_choose_geom_col_impl__impl", (DL_FUNC) &savvy_tr_vect_choose_geom_col_impl__impl, 1},
    {"savvy_tr_vect_export_arrow_stream_impl__impl", (DL_FUNC) &savvy_tr_vect_export_arrow_stream_impl__impl, 5},
    {"savvy_tr_vect_import_arrow_stream_impl__impl", (DL_FUNC) &savvy_tr_vect_import_arrow_stream_impl__impl, 7},
    {"savvy_tr_version_impl__impl", (DL_FUNC) &savvy_tr_version_impl__impl, 0},
    {"savvy_tr_warp_impl__impl", (DL_FUNC) &savvy_tr_warp_impl__impl, 8},
    {"savvy_tr_zonal_impl__impl", (DL_FUNC) &savvy_tr_zonal_impl__impl, 5},
    {"savvy_tr_zonal_weighted_impl__impl", (DL_FUNC) &savvy_tr_zonal_weighted_impl__impl, 6},
    {"savvy_TrCube_active_array__impl", (DL_FUNC) &savvy_TrCube_active_array__impl, 1},
    {"savvy_TrCube_array_paths__impl", (DL_FUNC) &savvy_TrCube_array_paths__impl, 1},
    {"savvy_TrCube_attributes_json__impl", (DL_FUNC) &savvy_TrCube_attributes_json__impl, 1},
    {"savvy_TrCube_data_type__impl", (DL_FUNC) &savvy_TrCube_data_type__impl, 1},
    {"savvy_TrCube_dim_names__impl", (DL_FUNC) &savvy_TrCube_dim_names__impl, 1},
    {"savvy_TrCube_driver_name__impl", (DL_FUNC) &savvy_TrCube_driver_name__impl, 1},
    {"savvy_TrCube_isel_axis_pos__impl", (DL_FUNC) &savvy_TrCube_isel_axis_pos__impl, 3},
    {"savvy_TrCube_isel_dim__impl", (DL_FUNC) &savvy_TrCube_isel_dim__impl, 3},
    {"savvy_TrCube_open_path__impl", (DL_FUNC) &savvy_TrCube_open_path__impl, 2},
    {"savvy_TrCube_read_buffer__impl", (DL_FUNC) &savvy_TrCube_read_buffer__impl, 1},
    {"savvy_TrCube_select_array__impl", (DL_FUNC) &savvy_TrCube_select_array__impl, 2},
    {"savvy_TrCube_shape__impl", (DL_FUNC) &savvy_TrCube_shape__impl, 1},
    {"savvy_TrCube_slice_axis_pos__impl", (DL_FUNC) &savvy_TrCube_slice_axis_pos__impl, 5},
    {"savvy_TrCube_slice_dim__impl", (DL_FUNC) &savvy_TrCube_slice_dim__impl, 5},
    {"savvy_TrCube_transpose__impl", (DL_FUNC) &savvy_TrCube_transpose__impl, 2},
    {"savvy_TrCube_write_zarr__impl", (DL_FUNC) &savvy_TrCube_write_zarr__impl, 2},
    {"savvy_TrRast_band_names__impl", (DL_FUNC) &savvy_TrRast_band_names__impl, 1},
    {"savvy_TrRast_crs_info__impl", (DL_FUNC) &savvy_TrRast_crs_info__impl, 1},
    {"savvy_TrRast_data_type__impl", (DL_FUNC) &savvy_TrRast_data_type__impl, 1},
    {"savvy_TrRast_dims__impl", (DL_FUNC) &savvy_TrRast_dims__impl, 1},
    {"savvy_TrRast_driver_name__impl", (DL_FUNC) &savvy_TrRast_driver_name__impl, 1},
    {"savvy_TrRast_extent__impl", (DL_FUNC) &savvy_TrRast_extent__impl, 1},
    {"savvy_TrRast_from_sparse__impl", (DL_FUNC) &savvy_TrRast_from_sparse__impl, 1},
    {"savvy_TrRast_from_values__impl", (DL_FUNC) &savvy_TrRast_from_values__impl, 10},
    {"savvy_TrRast_from_zarr_objects__impl", (DL_FUNC) &savvy_TrRast_from_zarr_objects__impl, 3},
    {"savvy_TrRast_geo_transform__impl", (DL_FUNC) &savvy_TrRast_geo_transform__impl, 1},
    {"savvy_TrRast_info_json__impl", (DL_FUNC) &savvy_TrRast_info_json__impl, 2},
    {"savvy_TrRast_is_lazy__impl", (DL_FUNC) &savvy_TrRast_is_lazy__impl, 1},
    {"savvy_TrRast_nodata__impl", (DL_FUNC) &savvy_TrRast_nodata__impl, 1},
    {"savvy_TrRast_open_bytes__impl", (DL_FUNC) &savvy_TrRast_open_bytes__impl, 3},
    {"savvy_TrRast_open_path__impl", (DL_FUNC) &savvy_TrRast_open_path__impl, 2},
    {"savvy_TrRast_overviews__impl", (DL_FUNC) &savvy_TrRast_overviews__impl, 1},
    {"savvy_TrRast_read_resampled__impl", (DL_FUNC) &savvy_TrRast_read_resampled__impl, 5},
    {"savvy_TrRast_read_window__impl", (DL_FUNC) &savvy_TrRast_read_window__impl, 8},
    {"savvy_TrRast_res__impl", (DL_FUNC) &savvy_TrRast_res__impl, 1},
    {"savvy_TrRast_source_path__impl", (DL_FUNC) &savvy_TrRast_source_path__impl, 1},
    {"savvy_TrRast_values__impl", (DL_FUNC) &savvy_TrRast_values__impl, 2},
    {"savvy_TrRast_with_band_names__impl", (DL_FUNC) &savvy_TrRast_with_band_names__impl, 2},
    {"savvy_TrRast_with_crs__impl", (DL_FUNC) &savvy_TrRast_with_crs__impl, 2},
    {"savvy_TrRast_write_bytes__impl", (DL_FUNC) &savvy_TrRast_write_bytes__impl, 9},
    {"savvy_TrRast_write_path__impl", (DL_FUNC) &savvy_TrRast_write_path__impl, 9},
    {"savvy_TrSparse_has_missing__impl", (DL_FUNC) &savvy_TrSparse_has_missing__impl, 1},
    {"savvy_TrSparse_insert__impl", (DL_FUNC) &savvy_TrSparse_insert__impl, 3},
    {"savvy_TrSparse_len_bytes__impl", (DL_FUNC) &savvy_TrSparse_len_bytes__impl, 1},
    {"savvy_TrSparse_missing_ranges__impl", (DL_FUNC) &savvy_TrSparse_missing_ranges__impl, 1},
    {"savvy_TrSparse_new__impl", (DL_FUNC) &savvy_TrSparse_new__impl, 2},
    {"savvy_TrSparse_stats__impl", (DL_FUNC) &savvy_TrSparse_stats__impl, 1},
    {"savvy_TrSparse_trim__impl", (DL_FUNC) &savvy_TrSparse_trim__impl, 2},
    {"savvy_TrSparseObjects_has_missing__impl", (DL_FUNC) &savvy_TrSparseObjects_has_missing__impl, 1},
    {"savvy_TrSparseObjects_insert__impl", (DL_FUNC) &savvy_TrSparseObjects_insert__impl, 6},
    {"savvy_TrSparseObjects_insert_missing__impl", (DL_FUNC) &savvy_TrSparseObjects_insert_missing__impl, 5},
    {"savvy_TrSparseObjects_missing_requests__impl", (DL_FUNC) &savvy_TrSparseObjects_missing_requests__impl, 1},
    {"savvy_TrSparseObjects_new__impl", (DL_FUNC) &savvy_TrSparseObjects_new__impl, 0},
    {"savvy_TrTiles_from_bytes__impl", (DL_FUNC) &savvy_TrTiles_from_bytes__impl, 1},
    {"savvy_TrTiles_from_sparse__impl", (DL_FUNC) &savvy_TrTiles_from_sparse__impl, 1},
    {"savvy_TrTiles_info__impl", (DL_FUNC) &savvy_TrTiles_info__impl, 1},
    {"savvy_TrTiles_open_path__impl", (DL_FUNC) &savvy_TrTiles_open_path__impl, 1},
    {"savvy_TrTiles_tile__impl", (DL_FUNC) &savvy_TrTiles_tile__impl, 4},
    {"savvy_TrVect_active_layer_name__impl", (DL_FUNC) &savvy_TrVect_active_layer_name__impl, 1},
    {"savvy_TrVect_attributes_df__impl", (DL_FUNC) &savvy_TrVect_attributes_df__impl, 1},
    {"savvy_TrVect_crs_info__impl", (DL_FUNC) &savvy_TrVect_crs_info__impl, 1},
    {"savvy_TrVect_dims__impl", (DL_FUNC) &savvy_TrVect_dims__impl, 1},
    {"savvy_TrVect_driver_name__impl", (DL_FUNC) &savvy_TrVect_driver_name__impl, 1},
    {"savvy_TrVect_extent__impl", (DL_FUNC) &savvy_TrVect_extent__impl, 1},
    {"savvy_TrVect_field_names__impl", (DL_FUNC) &savvy_TrVect_field_names__impl, 1},
    {"savvy_TrVect_from_flatgeobuf_sparse__impl", (DL_FUNC) &savvy_TrVect_from_flatgeobuf_sparse__impl, 3},
    {"savvy_TrVect_from_text__impl", (DL_FUNC) &savvy_TrVect_from_text__impl, 3},
    {"savvy_TrVect_from_wkb__impl", (DL_FUNC) &savvy_TrVect_from_wkb__impl, 6},
    {"savvy_TrVect_geom_type__impl", (DL_FUNC) &savvy_TrVect_geom_type__impl, 1},
    {"savvy_TrVect_info_json__impl", (DL_FUNC) &savvy_TrVect_info_json__impl, 1},
    {"savvy_TrVect_layer_names__impl", (DL_FUNC) &savvy_TrVect_layer_names__impl, 1},
    {"savvy_TrVect_open_bytes__impl", (DL_FUNC) &savvy_TrVect_open_bytes__impl, 6},
    {"savvy_TrVect_open_path__impl", (DL_FUNC) &savvy_TrVect_open_path__impl, 5},
    {"savvy_TrVect_point_xy__impl", (DL_FUNC) &savvy_TrVect_point_xy__impl, 1},
    {"savvy_TrVect_reproject__impl", (DL_FUNC) &savvy_TrVect_reproject__impl, 2},
    {"savvy_TrVect_source_path__impl", (DL_FUNC) &savvy_TrVect_source_path__impl, 1},
    {"savvy_TrVect_subset_rows__impl", (DL_FUNC) &savvy_TrVect_subset_rows__impl, 2},
    {"savvy_TrVect_with_active_layer__impl", (DL_FUNC) &savvy_TrVect_with_active_layer__impl, 2},
    {"savvy_TrVect_with_crs__impl", (DL_FUNC) &savvy_TrVect_with_crs__impl, 2},
    {"savvy_TrVect_wkb_list__impl", (DL_FUNC) &savvy_TrVect_wkb_list__impl, 1},
    {"savvy_TrVect_wkt_vec__impl", (DL_FUNC) &savvy_TrVect_wkt_vec__impl, 1},
    {"savvy_TrVect_write_bytes__impl", (DL_FUNC) &savvy_TrVect_write_bytes__impl, 3},
    {"savvy_TrVect_write_path__impl", (DL_FUNC) &savvy_TrVect_write_path__impl, 6},
    {NULL, NULL, 0}
};

void R_init_terrio(DllInfo *dll) {
    R_registerRoutines(dll, NULL, CallEntries, NULL, NULL);
    R_useDynamicSymbols(dll, FALSE);

    // Functions for initialization, if any.
    savvy_terrio_init_hook__impl(dll);
}
