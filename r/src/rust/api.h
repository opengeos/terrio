SEXP savvy_terrio_init_hook__ffi(DllInfo* c_arg___dll);
SEXP savvy_tr_clear_http_cache_impl__ffi(void);
SEXP savvy_tr_clear_path_specific_options_impl__ffi(SEXP c_arg__prefix, SEXP c_arg__has_prefix);
SEXP savvy_tr_clip_vector_impl__ffi(SEXP c_arg__src_str, SEXP c_arg__ext, SEXP c_arg__geometry_text, SEXP c_arg__like_str, SEXP c_arg__like_vect_active_only, SEXP c_arg__crs, SEXP c_arg__layer, SEXP c_arg__like_layer, SEXP c_arg__like_where, SEXP c_arg__like_sql, SEXP c_arg__src_vect, SEXP c_arg__geometry_vect, SEXP c_arg__like_vect, SEXP c_arg__like_rast);
SEXP savvy_tr_contour_impl__ffi(SEXP c_arg__r, SEXP c_arg__band, SEXP c_arg__interval, SEXP c_arg__offset, SEXP c_arg__exp_base, SEXP c_arg__levels, SEXP c_arg__nodata, SEXP c_arg__ignore_nodata, SEXP c_arg__with_z, SEXP c_arg__field_name, SEXP c_arg__polygons, SEXP c_arg__min_field_name, SEXP c_arg__max_field_name, SEXP c_arg__layer_name);
SEXP savvy_tr_crop_bbox_impl__ffi(SEXP c_arg__r, SEXP c_arg__ext, SEXP c_arg__snap);
SEXP savvy_tr_crop_vect_impl__ffi(SEXP c_arg__r, SEXP c_arg__v, SEXP c_arg__snap);
SEXP savvy_tr_dem_impl__ffi(SEXP c_arg__r, SEXP c_arg__processing, SEXP c_arg__dst, SEXP c_arg__color_file, SEXP c_arg__band, SEXP c_arg__z, SEXP c_arg__scale, SEXP c_arg__xscale, SEXP c_arg__yscale, SEXP c_arg__azimuth, SEXP c_arg__altitude, SEXP c_arg__combined, SEXP c_arg__multidirectional, SEXP c_arg__igor, SEXP c_arg__alg, SEXP c_arg__percent, SEXP c_arg__trigonometric, SEXP c_arg__zero_for_flat, SEXP c_arg__compute_edges, SEXP c_arg__alpha, SEXP c_arg__exact_color_entry, SEXP c_arg__nearest_color_entry, SEXP c_arg__format, SEXP c_arg__compress, SEXP c_arg__tile_size, SEXP c_arg__bigtiff, SEXP c_arg__co_keys, SEXP c_arg__co_vals, SEXP c_arg__kernel_version, SEXP c_arg__max_memory_mib);
SEXP savvy_tr_dem_planned_bytes_impl__ffi(SEXP c_arg__r, SEXP c_arg__processing, SEXP c_arg__color_file, SEXP c_arg__band, SEXP c_arg__z, SEXP c_arg__scale, SEXP c_arg__xscale, SEXP c_arg__yscale, SEXP c_arg__azimuth, SEXP c_arg__altitude, SEXP c_arg__combined, SEXP c_arg__multidirectional, SEXP c_arg__igor, SEXP c_arg__alg, SEXP c_arg__percent, SEXP c_arg__trigonometric, SEXP c_arg__zero_for_flat, SEXP c_arg__compute_edges, SEXP c_arg__alpha, SEXP c_arg__exact_color_entry, SEXP c_arg__nearest_color_entry, SEXP c_arg__kernel_version);
SEXP savvy_tr_drivers_impl__ffi(SEXP c_arg__available_only);
SEXP savvy_tr_fill_nodata_impl__ffi(SEXP c_arg__r, SEXP c_arg__dst, SEXP c_arg__band, SEXP c_arg__max_distance, SEXP c_arg__interpolation, SEXP c_arg__smoothing_iterations, SEXP c_arg__format, SEXP c_arg__compress, SEXP c_arg__tile_size, SEXP c_arg__bigtiff, SEXP c_arg__co_keys, SEXP c_arg__co_vals, SEXP c_arg__mask);
SEXP savvy_tr_get_path_specific_option_impl__ffi(SEXP c_arg__path, SEXP c_arg__key);
SEXP savvy_tr_info_path_impl__ffi(SEXP c_arg__path, SEXP c_arg__stats);
SEXP savvy_tr_interpolate_na_impl__ffi(SEXP c_arg__r, SEXP c_arg__method, SEXP c_arg__band, SEXP c_arg__nan_missing, SEXP c_arg__mask);
SEXP savvy_tr_is_geometry_text_impl__ffi(SEXP c_arg__text);
SEXP savvy_tr_is_null_xptr_impl__ffi(SEXP c_arg__xptr);
SEXP savvy_tr_list_layers_impl__ffi(SEXP c_arg__path);
SEXP savvy_tr_mdim_local_source_path_impl__ffi(SEXP c_arg__path);
SEXP savvy_tr_mdim_preflight_dst_impl__ffi(SEXP c_arg__dst);
SEXP savvy_tr_mdim_reopen_path_impl__ffi(SEXP c_arg__path);
SEXP savvy_tr_network_stats_impl__ffi(void);
SEXP savvy_tr_open_bytes_impl__ffi(SEXP c_arg__raw, SEXP c_arg__filename, SEXP c_arg__lazy);
SEXP savvy_tr_parse_crs_impl__ffi(SEXP c_arg__crs);
SEXP savvy_tr_polygonize_impl__ffi(SEXP c_arg__r, SEXP c_arg__dst, SEXP c_arg__band, SEXP c_arg__field_name, SEXP c_arg__layer_name, SEXP c_arg__connectedness, SEXP c_arg__ignore_nodata, SEXP c_arg__format, SEXP c_arg__co_keys, SEXP c_arg__co_vals, SEXP c_arg__append, SEXP c_arg__overwrite, SEXP c_arg__mask);
SEXP savvy_tr_project_xy_impl__ffi(SEXP c_arg__x, SEXP c_arg__y, SEXP c_arg__z, SEXP c_arg__has_z, SEXP c_arg__from_crs, SEXP c_arg__to_crs, SEXP c_arg__src_epoch, SEXP c_arg__dst_epoch, SEXP c_arg__allow_ballpark, SEXP c_arg__only_best, SEXP c_arg__promote_to_3d);
SEXP savvy_tr_rasterize_impl__ffi(SEXP c_arg__v, SEXP c_arg__burn, SEXP c_arg__attribute, SEXP c_arg__where_clause, SEXP c_arg__res, SEXP c_arg__extent, SEXP c_arg__size, SEXP c_arg__target_aligned_pixels, SEXP c_arg__datatype, SEXP c_arg__init, SEXP c_arg__nodata, SEXP c_arg__all_touched, SEXP c_arg__add, SEXP c_arg__crs, SEXP c_arg__layers, SEXP c_arg__like, SEXP c_arg__background);
SEXP savvy_tr_reset_network_stats_impl__ffi(void);
SEXP savvy_tr_sample_impl__ffi(SEXP c_arg__r, SEXP c_arg__x, SEXP c_arg__y, SEXP c_arg__position_crs, SEXP c_arg__resampling, SEXP c_arg__bands, SEXP c_arg__overview, SEXP c_arg__unscale, SEXP c_arg__bind, SEXP c_arg__use_bit64, SEXP c_arg__v);
SEXP savvy_tr_set_path_specific_option_impl__ffi(SEXP c_arg__prefix, SEXP c_arg__key, SEXP c_arg__value, SEXP c_arg__clear);
SEXP savvy_tr_take_warnings_impl__ffi(void);
SEXP savvy_tr_threads_impl__ffi(SEXP c_arg__n);
SEXP savvy_tr_validate_cog_bytes_impl__ffi(SEXP c_arg__raw, SEXP c_arg__strict, SEXP c_arg__profile, SEXP c_arg__has_full_check, SEXP c_arg__full_check);
SEXP savvy_tr_validate_cog_path_impl__ffi(SEXP c_arg__path, SEXP c_arg__strict, SEXP c_arg__profile, SEXP c_arg__has_full_check, SEXP c_arg__full_check);
SEXP savvy_tr_vect_arrow_schema_impl__ffi(SEXP c_arg__v, SEXP c_arg__schema_xptr, SEXP c_arg__geometry_encoding, SEXP c_arg__coordinates, SEXP c_arg__geometry_column, SEXP c_arg__fid_column);
SEXP savvy_tr_vect_from_arrow_ipc_impl__ffi(SEXP c_arg__ipc_bytes, SEXP c_arg__layer_name, SEXP c_arg__crs);
SEXP savvy_tr_vect_from_arrow_stream_impl__ffi(SEXP c_arg__stream_xptr, SEXP c_arg__layer_name, SEXP c_arg__crs);
SEXP savvy_tr_vect_to_arrow_ipc_impl__ffi(SEXP c_arg__v, SEXP c_arg__geometry_encoding, SEXP c_arg__coordinates, SEXP c_arg__geometry_column, SEXP c_arg__fid_column);
SEXP savvy_tr_vect_to_arrow_stream_impl__ffi(SEXP c_arg__v, SEXP c_arg__stream_xptr, SEXP c_arg__geometry_encoding, SEXP c_arg__coordinates, SEXP c_arg__geometry_column, SEXP c_arg__fid_column);
SEXP savvy_tr_version_impl__ffi(void);
SEXP savvy_tr_warp_impl__ffi(SEXP c_arg__r, SEXP c_arg__dst_crs, SEXP c_arg__src_crs, SEXP c_arg__res, SEXP c_arg__extent, SEXP c_arg__size, SEXP c_arg__ext_crs, SEXP c_arg__resampling, SEXP c_arg__target_aligned_pixels, SEXP c_arg__crop_to_cutline, SEXP c_arg__cutline_all_touched, SEXP c_arg__src_nodata, SEXP c_arg__dst_nodata, SEXP c_arg__src_alpha, SEXP c_arg__dst_alpha, SEXP c_arg__datatype, SEXP c_arg__error_threshold, SEXP c_arg__overview, SEXP c_arg__kernel_version, SEXP c_arg__grid_invariant, SEXP c_arg__to_keys, SEXP c_arg__to_vals, SEXP c_arg__wo_keys, SEXP c_arg__wo_vals, SEXP c_arg__gcp_pixel, SEXP c_arg__gcp_line, SEXP c_arg__gcp_x, SEXP c_arg__gcp_y, SEXP c_arg__gcp_z, SEXP c_arg__gcp_id, SEXP c_arg__gcp_info, SEXP c_arg__order, SEXP c_arg__gcp_method, SEXP c_arg__force_file_rpc, SEXP c_arg__rpc_keys, SEXP c_arg__rpc_vals, SEXP c_arg__meta_path, SEXP c_arg__dst, SEXP c_arg__format, SEXP c_arg__compress, SEXP c_arg__tile_size, SEXP c_arg__bigtiff, SEXP c_arg__copy_metadata, SEXP c_arg__co_keys, SEXP c_arg__co_vals, SEXP c_arg__cutline, SEXP c_arg__init);
SEXP savvy_tr_warp_planned_bytes_impl__ffi(SEXP c_arg__r, SEXP c_arg__dst_crs, SEXP c_arg__src_crs, SEXP c_arg__res, SEXP c_arg__extent, SEXP c_arg__size, SEXP c_arg__ext_crs, SEXP c_arg__resampling, SEXP c_arg__target_aligned_pixels, SEXP c_arg__crop_to_cutline, SEXP c_arg__cutline_all_touched, SEXP c_arg__src_nodata, SEXP c_arg__dst_nodata, SEXP c_arg__src_alpha, SEXP c_arg__dst_alpha, SEXP c_arg__datatype, SEXP c_arg__error_threshold, SEXP c_arg__overview, SEXP c_arg__kernel_version, SEXP c_arg__grid_invariant, SEXP c_arg__to_keys, SEXP c_arg__to_vals, SEXP c_arg__wo_keys, SEXP c_arg__wo_vals, SEXP c_arg__gcp_pixel, SEXP c_arg__gcp_line, SEXP c_arg__gcp_x, SEXP c_arg__gcp_y, SEXP c_arg__gcp_z, SEXP c_arg__gcp_id, SEXP c_arg__gcp_info, SEXP c_arg__order, SEXP c_arg__gcp_method, SEXP c_arg__force_file_rpc, SEXP c_arg__rpc_keys, SEXP c_arg__rpc_vals, SEXP c_arg__meta_path, SEXP c_arg__has_init, SEXP c_arg__cutline);

// methods and associated functions for TrMdim
SEXP savvy_TrMdim_array__ffi(SEXP self__, SEXP c_arg__name);
SEXP savvy_TrMdim_array_paths__ffi(SEXP self__);
SEXP savvy_TrMdim_group_paths__ffi(SEXP self__);
SEXP savvy_TrMdim_info_json__ffi(SEXP self__);
SEXP savvy_TrMdim_info_text__ffi(SEXP self__);
SEXP savvy_TrMdim_open_bytes__ffi(SEXP c_arg__bytes);
SEXP savvy_TrMdim_open_path__ffi(SEXP c_arg__path);
SEXP savvy_TrMdim_open_zarr_store__ffi(SEXP c_arg__keys, SEXP c_arg__values);
SEXP savvy_TrMdim_to_bytes__ffi(SEXP self__);
SEXP savvy_TrMdim_to_zarr_store__ffi(SEXP self__);
SEXP savvy_TrMdim_write_path__ffi(SEXP self__, SEXP c_arg__path);

// methods and associated functions for TrMdimArray
SEXP savvy_TrMdimArray_dim_names__ffi(SEXP self__);
SEXP savvy_TrMdimArray_dtype__ffi(SEXP self__);
SEXP savvy_TrMdimArray_info_json__ffi(SEXP self__);
SEXP savvy_TrMdimArray_isel_axis__ffi(SEXP self__, SEXP c_arg__axis0, SEXP c_arg__index0);
SEXP savvy_TrMdimArray_isel_name__ffi(SEXP self__, SEXP c_arg__dimension, SEXP c_arg__index0);
SEXP savvy_TrMdimArray_path__ffi(SEXP self__);
SEXP savvy_TrMdimArray_read_buffer__ffi(SEXP self__);
SEXP savvy_TrMdimArray_shape__ffi(SEXP self__);
SEXP savvy_TrMdimArray_slice_axis__ffi(SEXP self__, SEXP c_arg__axis0, SEXP c_arg__start0, SEXP c_arg__count, SEXP c_arg__step);
SEXP savvy_TrMdimArray_slice_name__ffi(SEXP self__, SEXP c_arg__dimension, SEXP c_arg__start0, SEXP c_arg__count, SEXP c_arg__step);
SEXP savvy_TrMdimArray_transpose_axes__ffi(SEXP self__, SEXP c_arg__order0);
SEXP savvy_TrMdimArray_transpose_names__ffi(SEXP self__, SEXP c_arg__names);

// methods and associated functions for TrMdimMosaicPlan
SEXP savvy_TrMdimMosaicPlan_add__ffi(SEXP self__, SEXP c_arg__ds);
SEXP savvy_TrMdimMosaicPlan_new__ffi(void);
SEXP savvy_TrMdimMosaicPlan_run__ffi(SEXP self__, SEXP c_arg__arrays);

// methods and associated functions for TrMosaicPlan
SEXP savvy_TrMosaicPlan_add_path__ffi(SEXP self__, SEXP c_arg__path);
SEXP savvy_TrMosaicPlan_add_rast__ffi(SEXP self__, SEXP c_arg__r, SEXP c_arg__allow_path);
SEXP savvy_TrMosaicPlan_new__ffi(void);
SEXP savvy_TrMosaicPlan_run__ffi(SEXP self__, SEXP c_arg__dst, SEXP c_arg__resolution, SEXP c_arg__res, SEXP c_arg__extent, SEXP c_arg__ext_crs, SEXP c_arg__target_aligned_pixels, SEXP c_arg__separate, SEXP c_arg__bands, SEXP c_arg__nodata, SEXP c_arg__src_nodata, SEXP c_arg__dst_nodata, SEXP c_arg__resampling, SEXP c_arg__dst_crs, SEXP c_arg__format, SEXP c_arg__compress, SEXP c_arg__tile_size, SEXP c_arg__bigtiff, SEXP c_arg__co_keys, SEXP c_arg__co_vals);

// methods and associated functions for TrRast
SEXP savvy_TrRast_band_names__ffi(SEXP self__);
SEXP savvy_TrRast_crs_info__ffi(SEXP self__);
SEXP savvy_TrRast_data_type__ffi(SEXP self__);
SEXP savvy_TrRast_dims__ffi(SEXP self__);
SEXP savvy_TrRast_driver_name__ffi(SEXP self__);
SEXP savvy_TrRast_extent__ffi(SEXP self__);
SEXP savvy_TrRast_from_values__ffi(SEXP c_arg__values, SEXP c_arg__rows, SEXP c_arg__cols, SEXP c_arg__bands, SEXP c_arg__gt, SEXP c_arg__crs, SEXP c_arg__has_nodata, SEXP c_arg__nodata, SEXP c_arg__names, SEXP c_arg__data_type);
SEXP savvy_TrRast_info_json__ffi(SEXP self__, SEXP c_arg__stats);
SEXP savvy_TrRast_info_text__ffi(SEXP self__);
SEXP savvy_TrRast_is_lazy__ffi(SEXP self__);
SEXP savvy_TrRast_open_bytes__ffi(SEXP c_arg__raw, SEXP c_arg__name, SEXP c_arg__lazy);
SEXP savvy_TrRast_open_path__ffi(SEXP c_arg__path, SEXP c_arg__lazy);
SEXP savvy_TrRast_overviews__ffi(SEXP self__);
SEXP savvy_TrRast_read_window__ffi(SEXP self__, SEXP c_arg__col_off, SEXP c_arg__row_off, SEXP c_arg__width, SEXP c_arg__height, SEXP c_arg__bands, SEXP c_arg__overview, SEXP c_arg__unscale);
SEXP savvy_TrRast_res__ffi(SEXP self__);
SEXP savvy_TrRast_to_bytes__ffi(SEXP self__, SEXP c_arg__filename, SEXP c_arg__driver, SEXP c_arg__compress, SEXP c_arg__cog, SEXP c_arg__tile_size, SEXP c_arg__overviews, SEXP c_arg__co_keys, SEXP c_arg__co_vals);
SEXP savvy_TrRast_values__ffi(SEXP self__, SEXP c_arg__unscale);
SEXP savvy_TrRast_with_band_names__ffi(SEXP self__, SEXP c_arg__names);
SEXP savvy_TrRast_with_crs__ffi(SEXP self__, SEXP c_arg__crs);
SEXP savvy_TrRast_write_mask__ffi(SEXP self__, SEXP c_arg__path);
SEXP savvy_TrRast_write_path__ffi(SEXP self__, SEXP c_arg__path, SEXP c_arg__driver, SEXP c_arg__compress, SEXP c_arg__cog, SEXP c_arg__tile_size, SEXP c_arg__overviews, SEXP c_arg__co_keys, SEXP c_arg__co_vals);

// methods and associated functions for TrVect
SEXP savvy_TrVect_active_layer_name__ffi(SEXP self__);
SEXP savvy_TrVect_attributes_df__ffi(SEXP self__, SEXP c_arg__use_bit64);
SEXP savvy_TrVect_crs_info__ffi(SEXP self__);
SEXP savvy_TrVect_dims__ffi(SEXP self__);
SEXP savvy_TrVect_driver_name__ffi(SEXP self__);
SEXP savvy_TrVect_extent__ffi(SEXP self__);
SEXP savvy_TrVect_field_names__ffi(SEXP self__);
SEXP savvy_TrVect_from_points__ffi(SEXP c_arg__xs, SEXP c_arg__ys, SEXP c_arg__col_names, SEXP c_arg__col_types, SEXP c_arg__cols_list, SEXP c_arg__crs, SEXP c_arg__layer_name);
SEXP savvy_TrVect_from_text__ffi(SEXP c_arg__text, SEXP c_arg__name, SEXP c_arg__crs);
SEXP savvy_TrVect_from_wkb__ffi(SEXP c_arg__wkb_list, SEXP c_arg__col_names, SEXP c_arg__col_types, SEXP c_arg__cols_list, SEXP c_arg__crs, SEXP c_arg__layer_name);
SEXP savvy_TrVect_geom_type__ffi(SEXP self__);
SEXP savvy_TrVect_info_json__ffi(SEXP self__);
SEXP savvy_TrVect_info_text__ffi(SEXP self__);
SEXP savvy_TrVect_layer_names__ffi(SEXP self__);
SEXP savvy_TrVect_open_bytes__ffi(SEXP c_arg__raw, SEXP c_arg__name, SEXP c_arg__layer, SEXP c_arg__bbox, SEXP c_arg__skip, SEXP c_arg__max_features, SEXP c_arg__oo_keys, SEXP c_arg__oo_vals);
SEXP savvy_TrVect_open_path__ffi(SEXP c_arg__path, SEXP c_arg__layer, SEXP c_arg__bbox, SEXP c_arg__skip, SEXP c_arg__max_features, SEXP c_arg__oo_keys, SEXP c_arg__oo_vals);
SEXP savvy_TrVect_subset_cols__ffi(SEXP self__, SEXP c_arg__indices);
SEXP savvy_TrVect_subset_rows__ffi(SEXP self__, SEXP c_arg__indices_1based);
SEXP savvy_TrVect_to_bytes__ffi(SEXP self__, SEXP c_arg__filename, SEXP c_arg__driver, SEXP c_arg__co_keys, SEXP c_arg__co_vals, SEXP c_arg__all_layers);
SEXP savvy_TrVect_to_crs__ffi(SEXP self__, SEXP c_arg__crs);
SEXP savvy_TrVect_with_active_layer__ffi(SEXP self__, SEXP c_arg__layer);
SEXP savvy_TrVect_with_crs__ffi(SEXP self__, SEXP c_arg__crs);
SEXP savvy_TrVect_wkb_list__ffi(SEXP self__);
SEXP savvy_TrVect_wkt_vec__ffi(SEXP self__);
SEXP savvy_TrVect_write_path__ffi(SEXP self__, SEXP c_arg__path, SEXP c_arg__driver, SEXP c_arg__co_keys, SEXP c_arg__co_vals, SEXP c_arg__all_layers);

// methods and associated functions for TrZonalPlan
SEXP savvy_TrZonalPlan_add__ffi(SEXP self__, SEXP c_arg__r, SEXP c_arg__bands, SEXP c_arg__prefix);
SEXP savvy_TrZonalPlan_new__ffi(void);
SEXP savvy_TrZonalPlan_run__ffi(SEXP self__, SEXP c_arg__zones, SEXP c_arg__layer, SEXP c_arg__stats, SEXP c_arg__all_touched, SEXP c_arg__dst_crs, SEXP c_arg__decimal_places, SEXP c_arg__fractional, SEXP c_arg__weight_band, SEXP c_arg__weights);
