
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

SEXP savvy_tr_clear_http_cache_impl__impl(void) {
    SEXP res = savvy_tr_clear_http_cache_impl__ffi();
    return handle_result(res);
}

SEXP savvy_tr_clear_path_specific_options_impl__impl(SEXP c_arg__prefix, SEXP c_arg__has_prefix) {
    SEXP res = savvy_tr_clear_path_specific_options_impl__ffi(c_arg__prefix, c_arg__has_prefix);
    return handle_result(res);
}

SEXP savvy_tr_clip_vector_impl__impl(SEXP c_arg__src_str, SEXP c_arg__ext, SEXP c_arg__geometry_text, SEXP c_arg__like_str, SEXP c_arg__like_vect_active_only, SEXP c_arg__crs, SEXP c_arg__layer, SEXP c_arg__like_layer, SEXP c_arg__like_where, SEXP c_arg__like_sql, SEXP c_arg__src_vect, SEXP c_arg__geometry_vect, SEXP c_arg__like_vect, SEXP c_arg__like_rast) {
    SEXP res = savvy_tr_clip_vector_impl__ffi(c_arg__src_str, c_arg__ext, c_arg__geometry_text, c_arg__like_str, c_arg__like_vect_active_only, c_arg__crs, c_arg__layer, c_arg__like_layer, c_arg__like_where, c_arg__like_sql, c_arg__src_vect, c_arg__geometry_vect, c_arg__like_vect, c_arg__like_rast);
    return handle_result(res);
}

SEXP savvy_tr_contour_impl__impl(SEXP c_arg__r, SEXP c_arg__band, SEXP c_arg__interval, SEXP c_arg__offset, SEXP c_arg__exp_base, SEXP c_arg__levels, SEXP c_arg__nodata, SEXP c_arg__ignore_nodata, SEXP c_arg__with_z, SEXP c_arg__field_name, SEXP c_arg__polygons, SEXP c_arg__min_field_name, SEXP c_arg__max_field_name, SEXP c_arg__layer_name) {
    SEXP res = savvy_tr_contour_impl__ffi(c_arg__r, c_arg__band, c_arg__interval, c_arg__offset, c_arg__exp_base, c_arg__levels, c_arg__nodata, c_arg__ignore_nodata, c_arg__with_z, c_arg__field_name, c_arg__polygons, c_arg__min_field_name, c_arg__max_field_name, c_arg__layer_name);
    return handle_result(res);
}

SEXP savvy_tr_crop_bbox_impl__impl(SEXP c_arg__r, SEXP c_arg__ext, SEXP c_arg__snap) {
    SEXP res = savvy_tr_crop_bbox_impl__ffi(c_arg__r, c_arg__ext, c_arg__snap);
    return handle_result(res);
}

SEXP savvy_tr_crop_vect_impl__impl(SEXP c_arg__r, SEXP c_arg__v, SEXP c_arg__snap) {
    SEXP res = savvy_tr_crop_vect_impl__ffi(c_arg__r, c_arg__v, c_arg__snap);
    return handle_result(res);
}

SEXP savvy_tr_dem_impl__impl(SEXP c_arg__r, SEXP c_arg__processing, SEXP c_arg__dst, SEXP c_arg__color_file, SEXP c_arg__band, SEXP c_arg__z, SEXP c_arg__scale, SEXP c_arg__xscale, SEXP c_arg__yscale, SEXP c_arg__azimuth, SEXP c_arg__altitude, SEXP c_arg__combined, SEXP c_arg__multidirectional, SEXP c_arg__igor, SEXP c_arg__alg, SEXP c_arg__percent, SEXP c_arg__trigonometric, SEXP c_arg__zero_for_flat, SEXP c_arg__compute_edges, SEXP c_arg__alpha, SEXP c_arg__exact_color_entry, SEXP c_arg__nearest_color_entry, SEXP c_arg__format, SEXP c_arg__compress, SEXP c_arg__tile_size, SEXP c_arg__bigtiff, SEXP c_arg__co_keys, SEXP c_arg__co_vals, SEXP c_arg__kernel_version, SEXP c_arg__max_memory_mib) {
    SEXP res = savvy_tr_dem_impl__ffi(c_arg__r, c_arg__processing, c_arg__dst, c_arg__color_file, c_arg__band, c_arg__z, c_arg__scale, c_arg__xscale, c_arg__yscale, c_arg__azimuth, c_arg__altitude, c_arg__combined, c_arg__multidirectional, c_arg__igor, c_arg__alg, c_arg__percent, c_arg__trigonometric, c_arg__zero_for_flat, c_arg__compute_edges, c_arg__alpha, c_arg__exact_color_entry, c_arg__nearest_color_entry, c_arg__format, c_arg__compress, c_arg__tile_size, c_arg__bigtiff, c_arg__co_keys, c_arg__co_vals, c_arg__kernel_version, c_arg__max_memory_mib);
    return handle_result(res);
}

SEXP savvy_tr_dem_planned_bytes_impl__impl(SEXP c_arg__r, SEXP c_arg__processing, SEXP c_arg__color_file, SEXP c_arg__band, SEXP c_arg__z, SEXP c_arg__scale, SEXP c_arg__xscale, SEXP c_arg__yscale, SEXP c_arg__azimuth, SEXP c_arg__altitude, SEXP c_arg__combined, SEXP c_arg__multidirectional, SEXP c_arg__igor, SEXP c_arg__alg, SEXP c_arg__percent, SEXP c_arg__trigonometric, SEXP c_arg__zero_for_flat, SEXP c_arg__compute_edges, SEXP c_arg__alpha, SEXP c_arg__exact_color_entry, SEXP c_arg__nearest_color_entry, SEXP c_arg__kernel_version) {
    SEXP res = savvy_tr_dem_planned_bytes_impl__ffi(c_arg__r, c_arg__processing, c_arg__color_file, c_arg__band, c_arg__z, c_arg__scale, c_arg__xscale, c_arg__yscale, c_arg__azimuth, c_arg__altitude, c_arg__combined, c_arg__multidirectional, c_arg__igor, c_arg__alg, c_arg__percent, c_arg__trigonometric, c_arg__zero_for_flat, c_arg__compute_edges, c_arg__alpha, c_arg__exact_color_entry, c_arg__nearest_color_entry, c_arg__kernel_version);
    return handle_result(res);
}

SEXP savvy_tr_drivers_impl__impl(SEXP c_arg__available_only) {
    SEXP res = savvy_tr_drivers_impl__ffi(c_arg__available_only);
    return handle_result(res);
}

SEXP savvy_tr_fill_nodata_impl__impl(SEXP c_arg__r, SEXP c_arg__dst, SEXP c_arg__band, SEXP c_arg__max_distance, SEXP c_arg__interpolation, SEXP c_arg__smoothing_iterations, SEXP c_arg__format, SEXP c_arg__compress, SEXP c_arg__tile_size, SEXP c_arg__bigtiff, SEXP c_arg__co_keys, SEXP c_arg__co_vals, SEXP c_arg__mask) {
    SEXP res = savvy_tr_fill_nodata_impl__ffi(c_arg__r, c_arg__dst, c_arg__band, c_arg__max_distance, c_arg__interpolation, c_arg__smoothing_iterations, c_arg__format, c_arg__compress, c_arg__tile_size, c_arg__bigtiff, c_arg__co_keys, c_arg__co_vals, c_arg__mask);
    return handle_result(res);
}

SEXP savvy_tr_get_path_specific_option_impl__impl(SEXP c_arg__path, SEXP c_arg__key) {
    SEXP res = savvy_tr_get_path_specific_option_impl__ffi(c_arg__path, c_arg__key);
    return handle_result(res);
}

SEXP savvy_tr_info_path_impl__impl(SEXP c_arg__path, SEXP c_arg__stats) {
    SEXP res = savvy_tr_info_path_impl__ffi(c_arg__path, c_arg__stats);
    return handle_result(res);
}

SEXP savvy_tr_interpolate_na_impl__impl(SEXP c_arg__r, SEXP c_arg__method, SEXP c_arg__band, SEXP c_arg__nan_missing, SEXP c_arg__mask) {
    SEXP res = savvy_tr_interpolate_na_impl__ffi(c_arg__r, c_arg__method, c_arg__band, c_arg__nan_missing, c_arg__mask);
    return handle_result(res);
}

SEXP savvy_tr_is_geometry_text_impl__impl(SEXP c_arg__text) {
    SEXP res = savvy_tr_is_geometry_text_impl__ffi(c_arg__text);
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

SEXP savvy_tr_mdim_local_source_path_impl__impl(SEXP c_arg__path) {
    SEXP res = savvy_tr_mdim_local_source_path_impl__ffi(c_arg__path);
    return handle_result(res);
}

SEXP savvy_tr_mdim_preflight_dst_impl__impl(SEXP c_arg__dst) {
    SEXP res = savvy_tr_mdim_preflight_dst_impl__ffi(c_arg__dst);
    return handle_result(res);
}

SEXP savvy_tr_mdim_reopen_path_impl__impl(SEXP c_arg__path) {
    SEXP res = savvy_tr_mdim_reopen_path_impl__ffi(c_arg__path);
    return handle_result(res);
}

SEXP savvy_tr_network_stats_impl__impl(void) {
    SEXP res = savvy_tr_network_stats_impl__ffi();
    return handle_result(res);
}

SEXP savvy_tr_open_bytes_impl__impl(SEXP c_arg__raw, SEXP c_arg__filename, SEXP c_arg__lazy) {
    SEXP res = savvy_tr_open_bytes_impl__ffi(c_arg__raw, c_arg__filename, c_arg__lazy);
    return handle_result(res);
}

SEXP savvy_tr_parse_crs_impl__impl(SEXP c_arg__crs) {
    SEXP res = savvy_tr_parse_crs_impl__ffi(c_arg__crs);
    return handle_result(res);
}

SEXP savvy_tr_polygonize_impl__impl(SEXP c_arg__r, SEXP c_arg__dst, SEXP c_arg__band, SEXP c_arg__field_name, SEXP c_arg__layer_name, SEXP c_arg__connectedness, SEXP c_arg__ignore_nodata, SEXP c_arg__format, SEXP c_arg__co_keys, SEXP c_arg__co_vals, SEXP c_arg__append, SEXP c_arg__overwrite, SEXP c_arg__mask) {
    SEXP res = savvy_tr_polygonize_impl__ffi(c_arg__r, c_arg__dst, c_arg__band, c_arg__field_name, c_arg__layer_name, c_arg__connectedness, c_arg__ignore_nodata, c_arg__format, c_arg__co_keys, c_arg__co_vals, c_arg__append, c_arg__overwrite, c_arg__mask);
    return handle_result(res);
}

SEXP savvy_tr_project_xy_impl__impl(SEXP c_arg__x, SEXP c_arg__y, SEXP c_arg__z, SEXP c_arg__has_z, SEXP c_arg__from_crs, SEXP c_arg__to_crs, SEXP c_arg__src_epoch, SEXP c_arg__dst_epoch, SEXP c_arg__allow_ballpark, SEXP c_arg__only_best, SEXP c_arg__promote_to_3d) {
    SEXP res = savvy_tr_project_xy_impl__ffi(c_arg__x, c_arg__y, c_arg__z, c_arg__has_z, c_arg__from_crs, c_arg__to_crs, c_arg__src_epoch, c_arg__dst_epoch, c_arg__allow_ballpark, c_arg__only_best, c_arg__promote_to_3d);
    return handle_result(res);
}

SEXP savvy_tr_rasterize_impl__impl(SEXP c_arg__v, SEXP c_arg__burn, SEXP c_arg__attribute, SEXP c_arg__where_clause, SEXP c_arg__res, SEXP c_arg__extent, SEXP c_arg__size, SEXP c_arg__target_aligned_pixels, SEXP c_arg__datatype, SEXP c_arg__init, SEXP c_arg__nodata, SEXP c_arg__all_touched, SEXP c_arg__add, SEXP c_arg__crs, SEXP c_arg__layers, SEXP c_arg__like, SEXP c_arg__background) {
    SEXP res = savvy_tr_rasterize_impl__ffi(c_arg__v, c_arg__burn, c_arg__attribute, c_arg__where_clause, c_arg__res, c_arg__extent, c_arg__size, c_arg__target_aligned_pixels, c_arg__datatype, c_arg__init, c_arg__nodata, c_arg__all_touched, c_arg__add, c_arg__crs, c_arg__layers, c_arg__like, c_arg__background);
    return handle_result(res);
}

SEXP savvy_tr_reset_network_stats_impl__impl(void) {
    SEXP res = savvy_tr_reset_network_stats_impl__ffi();
    return handle_result(res);
}

SEXP savvy_tr_sample_impl__impl(SEXP c_arg__r, SEXP c_arg__x, SEXP c_arg__y, SEXP c_arg__position_crs, SEXP c_arg__resampling, SEXP c_arg__bands, SEXP c_arg__overview, SEXP c_arg__unscale, SEXP c_arg__bind, SEXP c_arg__use_bit64, SEXP c_arg__v) {
    SEXP res = savvy_tr_sample_impl__ffi(c_arg__r, c_arg__x, c_arg__y, c_arg__position_crs, c_arg__resampling, c_arg__bands, c_arg__overview, c_arg__unscale, c_arg__bind, c_arg__use_bit64, c_arg__v);
    return handle_result(res);
}

SEXP savvy_tr_set_path_specific_option_impl__impl(SEXP c_arg__prefix, SEXP c_arg__key, SEXP c_arg__value, SEXP c_arg__clear) {
    SEXP res = savvy_tr_set_path_specific_option_impl__ffi(c_arg__prefix, c_arg__key, c_arg__value, c_arg__clear);
    return handle_result(res);
}

SEXP savvy_tr_take_warnings_impl__impl(void) {
    SEXP res = savvy_tr_take_warnings_impl__ffi();
    return handle_result(res);
}

SEXP savvy_tr_threads_impl__impl(SEXP c_arg__n) {
    SEXP res = savvy_tr_threads_impl__ffi(c_arg__n);
    return handle_result(res);
}

SEXP savvy_tr_validate_cog_bytes_impl__impl(SEXP c_arg__raw, SEXP c_arg__strict, SEXP c_arg__profile, SEXP c_arg__has_full_check, SEXP c_arg__full_check) {
    SEXP res = savvy_tr_validate_cog_bytes_impl__ffi(c_arg__raw, c_arg__strict, c_arg__profile, c_arg__has_full_check, c_arg__full_check);
    return handle_result(res);
}

SEXP savvy_tr_validate_cog_path_impl__impl(SEXP c_arg__path, SEXP c_arg__strict, SEXP c_arg__profile, SEXP c_arg__has_full_check, SEXP c_arg__full_check) {
    SEXP res = savvy_tr_validate_cog_path_impl__ffi(c_arg__path, c_arg__strict, c_arg__profile, c_arg__has_full_check, c_arg__full_check);
    return handle_result(res);
}

SEXP savvy_tr_vect_arrow_schema_impl__impl(SEXP c_arg__v, SEXP c_arg__schema_xptr, SEXP c_arg__geometry_encoding, SEXP c_arg__coordinates, SEXP c_arg__geometry_column, SEXP c_arg__fid_column) {
    SEXP res = savvy_tr_vect_arrow_schema_impl__ffi(c_arg__v, c_arg__schema_xptr, c_arg__geometry_encoding, c_arg__coordinates, c_arg__geometry_column, c_arg__fid_column);
    return handle_result(res);
}

SEXP savvy_tr_vect_from_arrow_ipc_impl__impl(SEXP c_arg__ipc_bytes, SEXP c_arg__layer_name, SEXP c_arg__crs) {
    SEXP res = savvy_tr_vect_from_arrow_ipc_impl__ffi(c_arg__ipc_bytes, c_arg__layer_name, c_arg__crs);
    return handle_result(res);
}

SEXP savvy_tr_vect_from_arrow_stream_impl__impl(SEXP c_arg__stream_xptr, SEXP c_arg__layer_name, SEXP c_arg__crs) {
    SEXP res = savvy_tr_vect_from_arrow_stream_impl__ffi(c_arg__stream_xptr, c_arg__layer_name, c_arg__crs);
    return handle_result(res);
}

SEXP savvy_tr_vect_to_arrow_ipc_impl__impl(SEXP c_arg__v, SEXP c_arg__geometry_encoding, SEXP c_arg__coordinates, SEXP c_arg__geometry_column, SEXP c_arg__fid_column) {
    SEXP res = savvy_tr_vect_to_arrow_ipc_impl__ffi(c_arg__v, c_arg__geometry_encoding, c_arg__coordinates, c_arg__geometry_column, c_arg__fid_column);
    return handle_result(res);
}

SEXP savvy_tr_vect_to_arrow_stream_impl__impl(SEXP c_arg__v, SEXP c_arg__stream_xptr, SEXP c_arg__geometry_encoding, SEXP c_arg__coordinates, SEXP c_arg__geometry_column, SEXP c_arg__fid_column) {
    SEXP res = savvy_tr_vect_to_arrow_stream_impl__ffi(c_arg__v, c_arg__stream_xptr, c_arg__geometry_encoding, c_arg__coordinates, c_arg__geometry_column, c_arg__fid_column);
    return handle_result(res);
}

SEXP savvy_tr_version_impl__impl(void) {
    SEXP res = savvy_tr_version_impl__ffi();
    return handle_result(res);
}

SEXP savvy_tr_warp_impl__impl(SEXP c_arg__r, SEXP c_arg__dst_crs, SEXP c_arg__src_crs, SEXP c_arg__res, SEXP c_arg__extent, SEXP c_arg__size, SEXP c_arg__ext_crs, SEXP c_arg__resampling, SEXP c_arg__target_aligned_pixels, SEXP c_arg__crop_to_cutline, SEXP c_arg__cutline_all_touched, SEXP c_arg__src_nodata, SEXP c_arg__dst_nodata, SEXP c_arg__src_alpha, SEXP c_arg__dst_alpha, SEXP c_arg__datatype, SEXP c_arg__error_threshold, SEXP c_arg__overview, SEXP c_arg__kernel_version, SEXP c_arg__grid_invariant, SEXP c_arg__to_keys, SEXP c_arg__to_vals, SEXP c_arg__wo_keys, SEXP c_arg__wo_vals, SEXP c_arg__gcp_pixel, SEXP c_arg__gcp_line, SEXP c_arg__gcp_x, SEXP c_arg__gcp_y, SEXP c_arg__gcp_z, SEXP c_arg__gcp_id, SEXP c_arg__gcp_info, SEXP c_arg__order, SEXP c_arg__gcp_method, SEXP c_arg__force_file_rpc, SEXP c_arg__rpc_keys, SEXP c_arg__rpc_vals, SEXP c_arg__meta_path, SEXP c_arg__dst, SEXP c_arg__format, SEXP c_arg__compress, SEXP c_arg__tile_size, SEXP c_arg__bigtiff, SEXP c_arg__copy_metadata, SEXP c_arg__co_keys, SEXP c_arg__co_vals, SEXP c_arg__cutline, SEXP c_arg__init) {
    SEXP res = savvy_tr_warp_impl__ffi(c_arg__r, c_arg__dst_crs, c_arg__src_crs, c_arg__res, c_arg__extent, c_arg__size, c_arg__ext_crs, c_arg__resampling, c_arg__target_aligned_pixels, c_arg__crop_to_cutline, c_arg__cutline_all_touched, c_arg__src_nodata, c_arg__dst_nodata, c_arg__src_alpha, c_arg__dst_alpha, c_arg__datatype, c_arg__error_threshold, c_arg__overview, c_arg__kernel_version, c_arg__grid_invariant, c_arg__to_keys, c_arg__to_vals, c_arg__wo_keys, c_arg__wo_vals, c_arg__gcp_pixel, c_arg__gcp_line, c_arg__gcp_x, c_arg__gcp_y, c_arg__gcp_z, c_arg__gcp_id, c_arg__gcp_info, c_arg__order, c_arg__gcp_method, c_arg__force_file_rpc, c_arg__rpc_keys, c_arg__rpc_vals, c_arg__meta_path, c_arg__dst, c_arg__format, c_arg__compress, c_arg__tile_size, c_arg__bigtiff, c_arg__copy_metadata, c_arg__co_keys, c_arg__co_vals, c_arg__cutline, c_arg__init);
    return handle_result(res);
}

SEXP savvy_tr_warp_planned_bytes_impl__impl(SEXP c_arg__r, SEXP c_arg__dst_crs, SEXP c_arg__src_crs, SEXP c_arg__res, SEXP c_arg__extent, SEXP c_arg__size, SEXP c_arg__ext_crs, SEXP c_arg__resampling, SEXP c_arg__target_aligned_pixels, SEXP c_arg__crop_to_cutline, SEXP c_arg__cutline_all_touched, SEXP c_arg__src_nodata, SEXP c_arg__dst_nodata, SEXP c_arg__src_alpha, SEXP c_arg__dst_alpha, SEXP c_arg__datatype, SEXP c_arg__error_threshold, SEXP c_arg__overview, SEXP c_arg__kernel_version, SEXP c_arg__grid_invariant, SEXP c_arg__to_keys, SEXP c_arg__to_vals, SEXP c_arg__wo_keys, SEXP c_arg__wo_vals, SEXP c_arg__gcp_pixel, SEXP c_arg__gcp_line, SEXP c_arg__gcp_x, SEXP c_arg__gcp_y, SEXP c_arg__gcp_z, SEXP c_arg__gcp_id, SEXP c_arg__gcp_info, SEXP c_arg__order, SEXP c_arg__gcp_method, SEXP c_arg__force_file_rpc, SEXP c_arg__rpc_keys, SEXP c_arg__rpc_vals, SEXP c_arg__meta_path, SEXP c_arg__has_init, SEXP c_arg__cutline) {
    SEXP res = savvy_tr_warp_planned_bytes_impl__ffi(c_arg__r, c_arg__dst_crs, c_arg__src_crs, c_arg__res, c_arg__extent, c_arg__size, c_arg__ext_crs, c_arg__resampling, c_arg__target_aligned_pixels, c_arg__crop_to_cutline, c_arg__cutline_all_touched, c_arg__src_nodata, c_arg__dst_nodata, c_arg__src_alpha, c_arg__dst_alpha, c_arg__datatype, c_arg__error_threshold, c_arg__overview, c_arg__kernel_version, c_arg__grid_invariant, c_arg__to_keys, c_arg__to_vals, c_arg__wo_keys, c_arg__wo_vals, c_arg__gcp_pixel, c_arg__gcp_line, c_arg__gcp_x, c_arg__gcp_y, c_arg__gcp_z, c_arg__gcp_id, c_arg__gcp_info, c_arg__order, c_arg__gcp_method, c_arg__force_file_rpc, c_arg__rpc_keys, c_arg__rpc_vals, c_arg__meta_path, c_arg__has_init, c_arg__cutline);
    return handle_result(res);
}

SEXP savvy_TrMdim_array__impl(SEXP self__, SEXP c_arg__name) {
    SEXP res = savvy_TrMdim_array__ffi(self__, c_arg__name);
    return handle_result(res);
}

SEXP savvy_TrMdim_array_paths__impl(SEXP self__) {
    SEXP res = savvy_TrMdim_array_paths__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrMdim_group_paths__impl(SEXP self__) {
    SEXP res = savvy_TrMdim_group_paths__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrMdim_info_json__impl(SEXP self__) {
    SEXP res = savvy_TrMdim_info_json__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrMdim_info_text__impl(SEXP self__) {
    SEXP res = savvy_TrMdim_info_text__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrMdim_open_bytes__impl(SEXP c_arg__bytes) {
    SEXP res = savvy_TrMdim_open_bytes__ffi(c_arg__bytes);
    return handle_result(res);
}

SEXP savvy_TrMdim_open_path__impl(SEXP c_arg__path) {
    SEXP res = savvy_TrMdim_open_path__ffi(c_arg__path);
    return handle_result(res);
}

SEXP savvy_TrMdim_open_zarr_store__impl(SEXP c_arg__keys, SEXP c_arg__values) {
    SEXP res = savvy_TrMdim_open_zarr_store__ffi(c_arg__keys, c_arg__values);
    return handle_result(res);
}

SEXP savvy_TrMdim_to_bytes__impl(SEXP self__) {
    SEXP res = savvy_TrMdim_to_bytes__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrMdim_to_zarr_store__impl(SEXP self__) {
    SEXP res = savvy_TrMdim_to_zarr_store__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrMdim_write_path__impl(SEXP self__, SEXP c_arg__path) {
    SEXP res = savvy_TrMdim_write_path__ffi(self__, c_arg__path);
    return handle_result(res);
}

SEXP savvy_TrMdimArray_dim_names__impl(SEXP self__) {
    SEXP res = savvy_TrMdimArray_dim_names__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrMdimArray_dtype__impl(SEXP self__) {
    SEXP res = savvy_TrMdimArray_dtype__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrMdimArray_info_json__impl(SEXP self__) {
    SEXP res = savvy_TrMdimArray_info_json__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrMdimArray_isel_axis__impl(SEXP self__, SEXP c_arg__axis0, SEXP c_arg__index0) {
    SEXP res = savvy_TrMdimArray_isel_axis__ffi(self__, c_arg__axis0, c_arg__index0);
    return handle_result(res);
}

SEXP savvy_TrMdimArray_isel_name__impl(SEXP self__, SEXP c_arg__dimension, SEXP c_arg__index0) {
    SEXP res = savvy_TrMdimArray_isel_name__ffi(self__, c_arg__dimension, c_arg__index0);
    return handle_result(res);
}

SEXP savvy_TrMdimArray_path__impl(SEXP self__) {
    SEXP res = savvy_TrMdimArray_path__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrMdimArray_read_buffer__impl(SEXP self__) {
    SEXP res = savvy_TrMdimArray_read_buffer__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrMdimArray_shape__impl(SEXP self__) {
    SEXP res = savvy_TrMdimArray_shape__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrMdimArray_slice_axis__impl(SEXP self__, SEXP c_arg__axis0, SEXP c_arg__start0, SEXP c_arg__count, SEXP c_arg__step) {
    SEXP res = savvy_TrMdimArray_slice_axis__ffi(self__, c_arg__axis0, c_arg__start0, c_arg__count, c_arg__step);
    return handle_result(res);
}

SEXP savvy_TrMdimArray_slice_name__impl(SEXP self__, SEXP c_arg__dimension, SEXP c_arg__start0, SEXP c_arg__count, SEXP c_arg__step) {
    SEXP res = savvy_TrMdimArray_slice_name__ffi(self__, c_arg__dimension, c_arg__start0, c_arg__count, c_arg__step);
    return handle_result(res);
}

SEXP savvy_TrMdimArray_transpose_axes__impl(SEXP self__, SEXP c_arg__order0) {
    SEXP res = savvy_TrMdimArray_transpose_axes__ffi(self__, c_arg__order0);
    return handle_result(res);
}

SEXP savvy_TrMdimArray_transpose_names__impl(SEXP self__, SEXP c_arg__names) {
    SEXP res = savvy_TrMdimArray_transpose_names__ffi(self__, c_arg__names);
    return handle_result(res);
}

SEXP savvy_TrMdimMosaicPlan_add__impl(SEXP self__, SEXP c_arg__ds) {
    SEXP res = savvy_TrMdimMosaicPlan_add__ffi(self__, c_arg__ds);
    return handle_result(res);
}

SEXP savvy_TrMdimMosaicPlan_new__impl(void) {
    SEXP res = savvy_TrMdimMosaicPlan_new__ffi();
    return handle_result(res);
}

SEXP savvy_TrMdimMosaicPlan_run__impl(SEXP self__, SEXP c_arg__arrays) {
    SEXP res = savvy_TrMdimMosaicPlan_run__ffi(self__, c_arg__arrays);
    return handle_result(res);
}

SEXP savvy_TrMosaicPlan_add_path__impl(SEXP self__, SEXP c_arg__path) {
    SEXP res = savvy_TrMosaicPlan_add_path__ffi(self__, c_arg__path);
    return handle_result(res);
}

SEXP savvy_TrMosaicPlan_add_rast__impl(SEXP self__, SEXP c_arg__r, SEXP c_arg__allow_path) {
    SEXP res = savvy_TrMosaicPlan_add_rast__ffi(self__, c_arg__r, c_arg__allow_path);
    return handle_result(res);
}

SEXP savvy_TrMosaicPlan_new__impl(void) {
    SEXP res = savvy_TrMosaicPlan_new__ffi();
    return handle_result(res);
}

SEXP savvy_TrMosaicPlan_run__impl(SEXP self__, SEXP c_arg__dst, SEXP c_arg__resolution, SEXP c_arg__res, SEXP c_arg__extent, SEXP c_arg__ext_crs, SEXP c_arg__target_aligned_pixels, SEXP c_arg__separate, SEXP c_arg__bands, SEXP c_arg__nodata, SEXP c_arg__src_nodata, SEXP c_arg__dst_nodata, SEXP c_arg__resampling, SEXP c_arg__dst_crs, SEXP c_arg__format, SEXP c_arg__compress, SEXP c_arg__tile_size, SEXP c_arg__bigtiff, SEXP c_arg__co_keys, SEXP c_arg__co_vals) {
    SEXP res = savvy_TrMosaicPlan_run__ffi(self__, c_arg__dst, c_arg__resolution, c_arg__res, c_arg__extent, c_arg__ext_crs, c_arg__target_aligned_pixels, c_arg__separate, c_arg__bands, c_arg__nodata, c_arg__src_nodata, c_arg__dst_nodata, c_arg__resampling, c_arg__dst_crs, c_arg__format, c_arg__compress, c_arg__tile_size, c_arg__bigtiff, c_arg__co_keys, c_arg__co_vals);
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

SEXP savvy_TrRast_from_values__impl(SEXP c_arg__values, SEXP c_arg__rows, SEXP c_arg__cols, SEXP c_arg__bands, SEXP c_arg__gt, SEXP c_arg__crs, SEXP c_arg__has_nodata, SEXP c_arg__nodata, SEXP c_arg__names, SEXP c_arg__data_type) {
    SEXP res = savvy_TrRast_from_values__ffi(c_arg__values, c_arg__rows, c_arg__cols, c_arg__bands, c_arg__gt, c_arg__crs, c_arg__has_nodata, c_arg__nodata, c_arg__names, c_arg__data_type);
    return handle_result(res);
}

SEXP savvy_TrRast_info_json__impl(SEXP self__, SEXP c_arg__stats) {
    SEXP res = savvy_TrRast_info_json__ffi(self__, c_arg__stats);
    return handle_result(res);
}

SEXP savvy_TrRast_info_text__impl(SEXP self__) {
    SEXP res = savvy_TrRast_info_text__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrRast_is_lazy__impl(SEXP self__) {
    SEXP res = savvy_TrRast_is_lazy__ffi(self__);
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

SEXP savvy_TrRast_read_window__impl(SEXP self__, SEXP c_arg__col_off, SEXP c_arg__row_off, SEXP c_arg__width, SEXP c_arg__height, SEXP c_arg__bands, SEXP c_arg__overview, SEXP c_arg__unscale) {
    SEXP res = savvy_TrRast_read_window__ffi(self__, c_arg__col_off, c_arg__row_off, c_arg__width, c_arg__height, c_arg__bands, c_arg__overview, c_arg__unscale);
    return handle_result(res);
}

SEXP savvy_TrRast_res__impl(SEXP self__) {
    SEXP res = savvy_TrRast_res__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrRast_to_bytes__impl(SEXP self__, SEXP c_arg__filename, SEXP c_arg__driver, SEXP c_arg__compress, SEXP c_arg__cog, SEXP c_arg__tile_size, SEXP c_arg__overviews, SEXP c_arg__co_keys, SEXP c_arg__co_vals) {
    SEXP res = savvy_TrRast_to_bytes__ffi(self__, c_arg__filename, c_arg__driver, c_arg__compress, c_arg__cog, c_arg__tile_size, c_arg__overviews, c_arg__co_keys, c_arg__co_vals);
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

SEXP savvy_TrRast_write_mask__impl(SEXP self__, SEXP c_arg__path) {
    SEXP res = savvy_TrRast_write_mask__ffi(self__, c_arg__path);
    return handle_result(res);
}

SEXP savvy_TrRast_write_path__impl(SEXP self__, SEXP c_arg__path, SEXP c_arg__driver, SEXP c_arg__compress, SEXP c_arg__cog, SEXP c_arg__tile_size, SEXP c_arg__overviews, SEXP c_arg__co_keys, SEXP c_arg__co_vals) {
    SEXP res = savvy_TrRast_write_path__ffi(self__, c_arg__path, c_arg__driver, c_arg__compress, c_arg__cog, c_arg__tile_size, c_arg__overviews, c_arg__co_keys, c_arg__co_vals);
    return handle_result(res);
}

SEXP savvy_TrVect_active_layer_name__impl(SEXP self__) {
    SEXP res = savvy_TrVect_active_layer_name__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrVect_attributes_df__impl(SEXP self__, SEXP c_arg__use_bit64) {
    SEXP res = savvy_TrVect_attributes_df__ffi(self__, c_arg__use_bit64);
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

SEXP savvy_TrVect_from_points__impl(SEXP c_arg__xs, SEXP c_arg__ys, SEXP c_arg__col_names, SEXP c_arg__col_types, SEXP c_arg__cols_list, SEXP c_arg__crs, SEXP c_arg__layer_name) {
    SEXP res = savvy_TrVect_from_points__ffi(c_arg__xs, c_arg__ys, c_arg__col_names, c_arg__col_types, c_arg__cols_list, c_arg__crs, c_arg__layer_name);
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

SEXP savvy_TrVect_info_text__impl(SEXP self__) {
    SEXP res = savvy_TrVect_info_text__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrVect_layer_names__impl(SEXP self__) {
    SEXP res = savvy_TrVect_layer_names__ffi(self__);
    return handle_result(res);
}

SEXP savvy_TrVect_open_bytes__impl(SEXP c_arg__raw, SEXP c_arg__name, SEXP c_arg__layer, SEXP c_arg__bbox, SEXP c_arg__skip, SEXP c_arg__max_features, SEXP c_arg__oo_keys, SEXP c_arg__oo_vals) {
    SEXP res = savvy_TrVect_open_bytes__ffi(c_arg__raw, c_arg__name, c_arg__layer, c_arg__bbox, c_arg__skip, c_arg__max_features, c_arg__oo_keys, c_arg__oo_vals);
    return handle_result(res);
}

SEXP savvy_TrVect_open_path__impl(SEXP c_arg__path, SEXP c_arg__layer, SEXP c_arg__bbox, SEXP c_arg__skip, SEXP c_arg__max_features, SEXP c_arg__oo_keys, SEXP c_arg__oo_vals) {
    SEXP res = savvy_TrVect_open_path__ffi(c_arg__path, c_arg__layer, c_arg__bbox, c_arg__skip, c_arg__max_features, c_arg__oo_keys, c_arg__oo_vals);
    return handle_result(res);
}

SEXP savvy_TrVect_subset_cols__impl(SEXP self__, SEXP c_arg__indices) {
    SEXP res = savvy_TrVect_subset_cols__ffi(self__, c_arg__indices);
    return handle_result(res);
}

SEXP savvy_TrVect_subset_rows__impl(SEXP self__, SEXP c_arg__indices_1based) {
    SEXP res = savvy_TrVect_subset_rows__ffi(self__, c_arg__indices_1based);
    return handle_result(res);
}

SEXP savvy_TrVect_to_bytes__impl(SEXP self__, SEXP c_arg__filename, SEXP c_arg__driver, SEXP c_arg__co_keys, SEXP c_arg__co_vals, SEXP c_arg__all_layers) {
    SEXP res = savvy_TrVect_to_bytes__ffi(self__, c_arg__filename, c_arg__driver, c_arg__co_keys, c_arg__co_vals, c_arg__all_layers);
    return handle_result(res);
}

SEXP savvy_TrVect_to_crs__impl(SEXP self__, SEXP c_arg__crs) {
    SEXP res = savvy_TrVect_to_crs__ffi(self__, c_arg__crs);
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

SEXP savvy_TrVect_write_path__impl(SEXP self__, SEXP c_arg__path, SEXP c_arg__driver, SEXP c_arg__co_keys, SEXP c_arg__co_vals, SEXP c_arg__all_layers) {
    SEXP res = savvy_TrVect_write_path__ffi(self__, c_arg__path, c_arg__driver, c_arg__co_keys, c_arg__co_vals, c_arg__all_layers);
    return handle_result(res);
}

SEXP savvy_TrZonalPlan_add__impl(SEXP self__, SEXP c_arg__r, SEXP c_arg__bands, SEXP c_arg__prefix) {
    SEXP res = savvy_TrZonalPlan_add__ffi(self__, c_arg__r, c_arg__bands, c_arg__prefix);
    return handle_result(res);
}

SEXP savvy_TrZonalPlan_new__impl(void) {
    SEXP res = savvy_TrZonalPlan_new__ffi();
    return handle_result(res);
}

SEXP savvy_TrZonalPlan_run__impl(SEXP self__, SEXP c_arg__zones, SEXP c_arg__layer, SEXP c_arg__stats, SEXP c_arg__all_touched, SEXP c_arg__dst_crs, SEXP c_arg__decimal_places, SEXP c_arg__fractional, SEXP c_arg__weight_band, SEXP c_arg__weights) {
    SEXP res = savvy_TrZonalPlan_run__ffi(self__, c_arg__zones, c_arg__layer, c_arg__stats, c_arg__all_touched, c_arg__dst_crs, c_arg__decimal_places, c_arg__fractional, c_arg__weight_band, c_arg__weights);
    return handle_result(res);
}


static const R_CallMethodDef CallEntries[] = {
    {"savvy_tr_clear_http_cache_impl__impl", (DL_FUNC) &savvy_tr_clear_http_cache_impl__impl, 0},
    {"savvy_tr_clear_path_specific_options_impl__impl", (DL_FUNC) &savvy_tr_clear_path_specific_options_impl__impl, 2},
    {"savvy_tr_clip_vector_impl__impl", (DL_FUNC) &savvy_tr_clip_vector_impl__impl, 14},
    {"savvy_tr_contour_impl__impl", (DL_FUNC) &savvy_tr_contour_impl__impl, 14},
    {"savvy_tr_crop_bbox_impl__impl", (DL_FUNC) &savvy_tr_crop_bbox_impl__impl, 3},
    {"savvy_tr_crop_vect_impl__impl", (DL_FUNC) &savvy_tr_crop_vect_impl__impl, 3},
    {"savvy_tr_dem_impl__impl", (DL_FUNC) &savvy_tr_dem_impl__impl, 30},
    {"savvy_tr_dem_planned_bytes_impl__impl", (DL_FUNC) &savvy_tr_dem_planned_bytes_impl__impl, 22},
    {"savvy_tr_drivers_impl__impl", (DL_FUNC) &savvy_tr_drivers_impl__impl, 1},
    {"savvy_tr_fill_nodata_impl__impl", (DL_FUNC) &savvy_tr_fill_nodata_impl__impl, 13},
    {"savvy_tr_get_path_specific_option_impl__impl", (DL_FUNC) &savvy_tr_get_path_specific_option_impl__impl, 2},
    {"savvy_tr_info_path_impl__impl", (DL_FUNC) &savvy_tr_info_path_impl__impl, 2},
    {"savvy_tr_interpolate_na_impl__impl", (DL_FUNC) &savvy_tr_interpolate_na_impl__impl, 5},
    {"savvy_tr_is_geometry_text_impl__impl", (DL_FUNC) &savvy_tr_is_geometry_text_impl__impl, 1},
    {"savvy_tr_is_null_xptr_impl__impl", (DL_FUNC) &savvy_tr_is_null_xptr_impl__impl, 1},
    {"savvy_tr_list_layers_impl__impl", (DL_FUNC) &savvy_tr_list_layers_impl__impl, 1},
    {"savvy_tr_mdim_local_source_path_impl__impl", (DL_FUNC) &savvy_tr_mdim_local_source_path_impl__impl, 1},
    {"savvy_tr_mdim_preflight_dst_impl__impl", (DL_FUNC) &savvy_tr_mdim_preflight_dst_impl__impl, 1},
    {"savvy_tr_mdim_reopen_path_impl__impl", (DL_FUNC) &savvy_tr_mdim_reopen_path_impl__impl, 1},
    {"savvy_tr_network_stats_impl__impl", (DL_FUNC) &savvy_tr_network_stats_impl__impl, 0},
    {"savvy_tr_open_bytes_impl__impl", (DL_FUNC) &savvy_tr_open_bytes_impl__impl, 3},
    {"savvy_tr_parse_crs_impl__impl", (DL_FUNC) &savvy_tr_parse_crs_impl__impl, 1},
    {"savvy_tr_polygonize_impl__impl", (DL_FUNC) &savvy_tr_polygonize_impl__impl, 13},
    {"savvy_tr_project_xy_impl__impl", (DL_FUNC) &savvy_tr_project_xy_impl__impl, 11},
    {"savvy_tr_rasterize_impl__impl", (DL_FUNC) &savvy_tr_rasterize_impl__impl, 17},
    {"savvy_tr_reset_network_stats_impl__impl", (DL_FUNC) &savvy_tr_reset_network_stats_impl__impl, 0},
    {"savvy_tr_sample_impl__impl", (DL_FUNC) &savvy_tr_sample_impl__impl, 11},
    {"savvy_tr_set_path_specific_option_impl__impl", (DL_FUNC) &savvy_tr_set_path_specific_option_impl__impl, 4},
    {"savvy_tr_take_warnings_impl__impl", (DL_FUNC) &savvy_tr_take_warnings_impl__impl, 0},
    {"savvy_tr_threads_impl__impl", (DL_FUNC) &savvy_tr_threads_impl__impl, 1},
    {"savvy_tr_validate_cog_bytes_impl__impl", (DL_FUNC) &savvy_tr_validate_cog_bytes_impl__impl, 5},
    {"savvy_tr_validate_cog_path_impl__impl", (DL_FUNC) &savvy_tr_validate_cog_path_impl__impl, 5},
    {"savvy_tr_vect_arrow_schema_impl__impl", (DL_FUNC) &savvy_tr_vect_arrow_schema_impl__impl, 6},
    {"savvy_tr_vect_from_arrow_ipc_impl__impl", (DL_FUNC) &savvy_tr_vect_from_arrow_ipc_impl__impl, 3},
    {"savvy_tr_vect_from_arrow_stream_impl__impl", (DL_FUNC) &savvy_tr_vect_from_arrow_stream_impl__impl, 3},
    {"savvy_tr_vect_to_arrow_ipc_impl__impl", (DL_FUNC) &savvy_tr_vect_to_arrow_ipc_impl__impl, 5},
    {"savvy_tr_vect_to_arrow_stream_impl__impl", (DL_FUNC) &savvy_tr_vect_to_arrow_stream_impl__impl, 6},
    {"savvy_tr_version_impl__impl", (DL_FUNC) &savvy_tr_version_impl__impl, 0},
    {"savvy_tr_warp_impl__impl", (DL_FUNC) &savvy_tr_warp_impl__impl, 47},
    {"savvy_tr_warp_planned_bytes_impl__impl", (DL_FUNC) &savvy_tr_warp_planned_bytes_impl__impl, 39},
    {"savvy_TrMdim_array__impl", (DL_FUNC) &savvy_TrMdim_array__impl, 2},
    {"savvy_TrMdim_array_paths__impl", (DL_FUNC) &savvy_TrMdim_array_paths__impl, 1},
    {"savvy_TrMdim_group_paths__impl", (DL_FUNC) &savvy_TrMdim_group_paths__impl, 1},
    {"savvy_TrMdim_info_json__impl", (DL_FUNC) &savvy_TrMdim_info_json__impl, 1},
    {"savvy_TrMdim_info_text__impl", (DL_FUNC) &savvy_TrMdim_info_text__impl, 1},
    {"savvy_TrMdim_open_bytes__impl", (DL_FUNC) &savvy_TrMdim_open_bytes__impl, 1},
    {"savvy_TrMdim_open_path__impl", (DL_FUNC) &savvy_TrMdim_open_path__impl, 1},
    {"savvy_TrMdim_open_zarr_store__impl", (DL_FUNC) &savvy_TrMdim_open_zarr_store__impl, 2},
    {"savvy_TrMdim_to_bytes__impl", (DL_FUNC) &savvy_TrMdim_to_bytes__impl, 1},
    {"savvy_TrMdim_to_zarr_store__impl", (DL_FUNC) &savvy_TrMdim_to_zarr_store__impl, 1},
    {"savvy_TrMdim_write_path__impl", (DL_FUNC) &savvy_TrMdim_write_path__impl, 2},
    {"savvy_TrMdimArray_dim_names__impl", (DL_FUNC) &savvy_TrMdimArray_dim_names__impl, 1},
    {"savvy_TrMdimArray_dtype__impl", (DL_FUNC) &savvy_TrMdimArray_dtype__impl, 1},
    {"savvy_TrMdimArray_info_json__impl", (DL_FUNC) &savvy_TrMdimArray_info_json__impl, 1},
    {"savvy_TrMdimArray_isel_axis__impl", (DL_FUNC) &savvy_TrMdimArray_isel_axis__impl, 3},
    {"savvy_TrMdimArray_isel_name__impl", (DL_FUNC) &savvy_TrMdimArray_isel_name__impl, 3},
    {"savvy_TrMdimArray_path__impl", (DL_FUNC) &savvy_TrMdimArray_path__impl, 1},
    {"savvy_TrMdimArray_read_buffer__impl", (DL_FUNC) &savvy_TrMdimArray_read_buffer__impl, 1},
    {"savvy_TrMdimArray_shape__impl", (DL_FUNC) &savvy_TrMdimArray_shape__impl, 1},
    {"savvy_TrMdimArray_slice_axis__impl", (DL_FUNC) &savvy_TrMdimArray_slice_axis__impl, 5},
    {"savvy_TrMdimArray_slice_name__impl", (DL_FUNC) &savvy_TrMdimArray_slice_name__impl, 5},
    {"savvy_TrMdimArray_transpose_axes__impl", (DL_FUNC) &savvy_TrMdimArray_transpose_axes__impl, 2},
    {"savvy_TrMdimArray_transpose_names__impl", (DL_FUNC) &savvy_TrMdimArray_transpose_names__impl, 2},
    {"savvy_TrMdimMosaicPlan_add__impl", (DL_FUNC) &savvy_TrMdimMosaicPlan_add__impl, 2},
    {"savvy_TrMdimMosaicPlan_new__impl", (DL_FUNC) &savvy_TrMdimMosaicPlan_new__impl, 0},
    {"savvy_TrMdimMosaicPlan_run__impl", (DL_FUNC) &savvy_TrMdimMosaicPlan_run__impl, 2},
    {"savvy_TrMosaicPlan_add_path__impl", (DL_FUNC) &savvy_TrMosaicPlan_add_path__impl, 2},
    {"savvy_TrMosaicPlan_add_rast__impl", (DL_FUNC) &savvy_TrMosaicPlan_add_rast__impl, 3},
    {"savvy_TrMosaicPlan_new__impl", (DL_FUNC) &savvy_TrMosaicPlan_new__impl, 0},
    {"savvy_TrMosaicPlan_run__impl", (DL_FUNC) &savvy_TrMosaicPlan_run__impl, 20},
    {"savvy_TrRast_band_names__impl", (DL_FUNC) &savvy_TrRast_band_names__impl, 1},
    {"savvy_TrRast_crs_info__impl", (DL_FUNC) &savvy_TrRast_crs_info__impl, 1},
    {"savvy_TrRast_data_type__impl", (DL_FUNC) &savvy_TrRast_data_type__impl, 1},
    {"savvy_TrRast_dims__impl", (DL_FUNC) &savvy_TrRast_dims__impl, 1},
    {"savvy_TrRast_driver_name__impl", (DL_FUNC) &savvy_TrRast_driver_name__impl, 1},
    {"savvy_TrRast_extent__impl", (DL_FUNC) &savvy_TrRast_extent__impl, 1},
    {"savvy_TrRast_from_values__impl", (DL_FUNC) &savvy_TrRast_from_values__impl, 10},
    {"savvy_TrRast_info_json__impl", (DL_FUNC) &savvy_TrRast_info_json__impl, 2},
    {"savvy_TrRast_info_text__impl", (DL_FUNC) &savvy_TrRast_info_text__impl, 1},
    {"savvy_TrRast_is_lazy__impl", (DL_FUNC) &savvy_TrRast_is_lazy__impl, 1},
    {"savvy_TrRast_open_bytes__impl", (DL_FUNC) &savvy_TrRast_open_bytes__impl, 3},
    {"savvy_TrRast_open_path__impl", (DL_FUNC) &savvy_TrRast_open_path__impl, 2},
    {"savvy_TrRast_overviews__impl", (DL_FUNC) &savvy_TrRast_overviews__impl, 1},
    {"savvy_TrRast_read_window__impl", (DL_FUNC) &savvy_TrRast_read_window__impl, 8},
    {"savvy_TrRast_res__impl", (DL_FUNC) &savvy_TrRast_res__impl, 1},
    {"savvy_TrRast_to_bytes__impl", (DL_FUNC) &savvy_TrRast_to_bytes__impl, 9},
    {"savvy_TrRast_values__impl", (DL_FUNC) &savvy_TrRast_values__impl, 2},
    {"savvy_TrRast_with_band_names__impl", (DL_FUNC) &savvy_TrRast_with_band_names__impl, 2},
    {"savvy_TrRast_with_crs__impl", (DL_FUNC) &savvy_TrRast_with_crs__impl, 2},
    {"savvy_TrRast_write_mask__impl", (DL_FUNC) &savvy_TrRast_write_mask__impl, 2},
    {"savvy_TrRast_write_path__impl", (DL_FUNC) &savvy_TrRast_write_path__impl, 9},
    {"savvy_TrVect_active_layer_name__impl", (DL_FUNC) &savvy_TrVect_active_layer_name__impl, 1},
    {"savvy_TrVect_attributes_df__impl", (DL_FUNC) &savvy_TrVect_attributes_df__impl, 2},
    {"savvy_TrVect_crs_info__impl", (DL_FUNC) &savvy_TrVect_crs_info__impl, 1},
    {"savvy_TrVect_dims__impl", (DL_FUNC) &savvy_TrVect_dims__impl, 1},
    {"savvy_TrVect_driver_name__impl", (DL_FUNC) &savvy_TrVect_driver_name__impl, 1},
    {"savvy_TrVect_extent__impl", (DL_FUNC) &savvy_TrVect_extent__impl, 1},
    {"savvy_TrVect_field_names__impl", (DL_FUNC) &savvy_TrVect_field_names__impl, 1},
    {"savvy_TrVect_from_points__impl", (DL_FUNC) &savvy_TrVect_from_points__impl, 7},
    {"savvy_TrVect_from_text__impl", (DL_FUNC) &savvy_TrVect_from_text__impl, 3},
    {"savvy_TrVect_from_wkb__impl", (DL_FUNC) &savvy_TrVect_from_wkb__impl, 6},
    {"savvy_TrVect_geom_type__impl", (DL_FUNC) &savvy_TrVect_geom_type__impl, 1},
    {"savvy_TrVect_info_json__impl", (DL_FUNC) &savvy_TrVect_info_json__impl, 1},
    {"savvy_TrVect_info_text__impl", (DL_FUNC) &savvy_TrVect_info_text__impl, 1},
    {"savvy_TrVect_layer_names__impl", (DL_FUNC) &savvy_TrVect_layer_names__impl, 1},
    {"savvy_TrVect_open_bytes__impl", (DL_FUNC) &savvy_TrVect_open_bytes__impl, 8},
    {"savvy_TrVect_open_path__impl", (DL_FUNC) &savvy_TrVect_open_path__impl, 7},
    {"savvy_TrVect_subset_cols__impl", (DL_FUNC) &savvy_TrVect_subset_cols__impl, 2},
    {"savvy_TrVect_subset_rows__impl", (DL_FUNC) &savvy_TrVect_subset_rows__impl, 2},
    {"savvy_TrVect_to_bytes__impl", (DL_FUNC) &savvy_TrVect_to_bytes__impl, 6},
    {"savvy_TrVect_to_crs__impl", (DL_FUNC) &savvy_TrVect_to_crs__impl, 2},
    {"savvy_TrVect_with_active_layer__impl", (DL_FUNC) &savvy_TrVect_with_active_layer__impl, 2},
    {"savvy_TrVect_with_crs__impl", (DL_FUNC) &savvy_TrVect_with_crs__impl, 2},
    {"savvy_TrVect_wkb_list__impl", (DL_FUNC) &savvy_TrVect_wkb_list__impl, 1},
    {"savvy_TrVect_wkt_vec__impl", (DL_FUNC) &savvy_TrVect_wkt_vec__impl, 1},
    {"savvy_TrVect_write_path__impl", (DL_FUNC) &savvy_TrVect_write_path__impl, 6},
    {"savvy_TrZonalPlan_add__impl", (DL_FUNC) &savvy_TrZonalPlan_add__impl, 4},
    {"savvy_TrZonalPlan_new__impl", (DL_FUNC) &savvy_TrZonalPlan_new__impl, 0},
    {"savvy_TrZonalPlan_run__impl", (DL_FUNC) &savvy_TrZonalPlan_run__impl, 10},
    {NULL, NULL, 0}
};

void R_init_terrio(DllInfo *dll) {
    R_registerRoutines(dll, NULL, CallEntries, NULL, NULL);
    R_useDynamicSymbols(dll, FALSE);

    // Functions for initialization, if any.
    savvy_terrio_init_hook__impl(dll);
}
