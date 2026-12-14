SEXP savvy_terrio_init_hook__ffi(DllInfo* c_arg___dll);
SEXP savvy_tr_abi_self_test_impl__ffi(SEXP c_arg__tmp_tif);
SEXP savvy_tr_alloc_arrow_stream_impl__ffi(void);
SEXP savvy_tr_base64_encode_impl__ffi(SEXP c_arg__raw);
SEXP savvy_tr_contour_impl__ffi(SEXP c_arg__r, SEXP c_arg__interval, SEXP c_arg__has_interval, SEXP c_arg__levels, SEXP c_arg__offset, SEXP c_arg__band, SEXP c_arg__polygons, SEXP c_arg__field_name);
SEXP savvy_tr_crop_bbox_impl__ffi(SEXP c_arg__r, SEXP c_arg__ext, SEXP c_arg__snap);
SEXP savvy_tr_crop_vect_impl__ffi(SEXP c_arg__r, SEXP c_arg__v, SEXP c_arg__mask, SEXP c_arg__touches);
SEXP savvy_tr_dem_impl__ffi(SEXP c_arg__r, SEXP c_arg__mode, SEXP c_arg__band, SEXP c_arg__z_factor, SEXP c_arg__scale, SEXP c_arg__has_scale, SEXP c_arg__azimuth, SEXP c_arg__altitude, SEXP c_arg__alg, SEXP c_arg__slope_percent, SEXP c_arg__compute_edges);
SEXP savvy_tr_detect_bytes_kind_impl__ffi(SEXP c_arg__raw, SEXP c_arg__name);
SEXP savvy_tr_drivers_impl__ffi(SEXP c_arg__available_only);
SEXP savvy_tr_etag_validator_impl__ffi(SEXP c_arg__raw);
SEXP savvy_tr_geoparquet_meta_build_impl__ffi(SEXP c_arg__v, SEXP c_arg__geom_col, SEXP c_arg__bbox_col);
SEXP savvy_tr_geoparquet_meta_parse_impl__ffi(SEXP c_arg__geo_json);
SEXP savvy_tr_info_path_impl__ffi(SEXP c_arg__path, SEXP c_arg__stats);
SEXP savvy_tr_is_null_xptr_impl__ffi(SEXP c_arg__xptr);
SEXP savvy_tr_list_layers_impl__ffi(SEXP c_arg__path);
SEXP savvy_tr_move_arrow_stream_impl__ffi(SEXP c_arg__src_xptr, SEXP c_arg__dst_xptr);
SEXP savvy_tr_parse_crs_impl__ffi(SEXP c_arg__crs);
SEXP savvy_tr_project_xy_impl__ffi(SEXP c_arg__x, SEXP c_arg__y, SEXP c_arg__from_crs, SEXP c_arg__to_crs);
SEXP savvy_tr_rasterize_impl__ffi(SEXP c_arg__v, SEXP c_arg__template, SEXP c_arg__field, SEXP c_arg__burn, SEXP c_arg__init, SEXP c_arg__has_init, SEXP c_arg__nodata, SEXP c_arg__has_nodata, SEXP c_arg__touches, SEXP c_arg__add, SEXP c_arg__update);
SEXP savvy_tr_sample_impl__ffi(SEXP c_arg__r, SEXP c_arg__x, SEXP c_arg__y, SEXP c_arg__crs, SEXP c_arg__method, SEXP c_arg__bands, SEXP c_arg__overview, SEXP c_arg__unscale);
SEXP savvy_tr_threads_impl__ffi(SEXP c_arg__n);
SEXP savvy_tr_validate_cog_bytes_impl__ffi(SEXP c_arg__raw, SEXP c_arg__strict, SEXP c_arg__profile);
SEXP savvy_tr_validate_cog_path_impl__ffi(SEXP c_arg__path, SEXP c_arg__strict, SEXP c_arg__profile);
SEXP savvy_tr_vect_choose_geom_col_impl__ffi(SEXP c_arg__v);
SEXP savvy_tr_vect_export_arrow_stream_impl__ffi(SEXP c_arg__v, SEXP c_arg__stream_xptr, SEXP c_arg__batch_size, SEXP c_arg__include_bbox, SEXP c_arg__bbox_col_name);
SEXP savvy_tr_vect_import_arrow_stream_impl__ffi(SEXP c_arg__stream_xptr, SEXP c_arg__geom_col_hint, SEXP c_arg__crs_override, SEXP c_arg__bbox_filter, SEXP c_arg__drop_cols, SEXP c_arg__strict_unsupported, SEXP c_arg__layer_name);
SEXP savvy_tr_version_impl__ffi(void);
SEXP savvy_tr_warp_impl__ffi(SEXP c_arg__r, SEXP c_arg__dst_crs, SEXP c_arg__src_crs, SEXP c_arg__res, SEXP c_arg__extent, SEXP c_arg__size, SEXP c_arg__method, SEXP c_arg__tap);
SEXP savvy_tr_zonal_impl__ffi(SEXP c_arg__r, SEXP c_arg__zones, SEXP c_arg__stats, SEXP c_arg__fractional, SEXP c_arg__touches);
SEXP savvy_tr_zonal_weighted_impl__ffi(SEXP c_arg__r, SEXP c_arg__zones, SEXP c_arg__weight_rast, SEXP c_arg__stats, SEXP c_arg__fractional, SEXP c_arg__touches);

// methods and associated functions for TrCube
SEXP savvy_TrCube_active_array__ffi(SEXP self__);
SEXP savvy_TrCube_array_paths__ffi(SEXP self__);
SEXP savvy_TrCube_attributes_json__ffi(SEXP self__);
SEXP savvy_TrCube_data_type__ffi(SEXP self__);
SEXP savvy_TrCube_dim_names__ffi(SEXP self__);
SEXP savvy_TrCube_driver_name__ffi(SEXP self__);
SEXP savvy_TrCube_isel_axis_pos__ffi(SEXP self__, SEXP c_arg__axis_0based, SEXP c_arg__index_0based);
SEXP savvy_TrCube_isel_dim__ffi(SEXP self__, SEXP c_arg__dimension, SEXP c_arg__index_0based);
SEXP savvy_TrCube_open_path__ffi(SEXP c_arg__path, SEXP c_arg__array);
SEXP savvy_TrCube_read_buffer__ffi(SEXP self__);
SEXP savvy_TrCube_select_array__ffi(SEXP self__, SEXP c_arg__array);
SEXP savvy_TrCube_shape__ffi(SEXP self__);
SEXP savvy_TrCube_slice_axis_pos__ffi(SEXP self__, SEXP c_arg__axis_0based, SEXP c_arg__start_0based, SEXP c_arg__count, SEXP c_arg__step);
SEXP savvy_TrCube_slice_dim__ffi(SEXP self__, SEXP c_arg__dimension, SEXP c_arg__start_0based, SEXP c_arg__count, SEXP c_arg__step);
SEXP savvy_TrCube_transpose__ffi(SEXP self__, SEXP c_arg__perm_0based);
SEXP savvy_TrCube_write_zarr__ffi(SEXP self__, SEXP c_arg__path);

// methods and associated functions for TrRast
SEXP savvy_TrRast_band_names__ffi(SEXP self__);
SEXP savvy_TrRast_crs_info__ffi(SEXP self__);
SEXP savvy_TrRast_data_type__ffi(SEXP self__);
SEXP savvy_TrRast_dims__ffi(SEXP self__);
SEXP savvy_TrRast_driver_name__ffi(SEXP self__);
SEXP savvy_TrRast_extent__ffi(SEXP self__);
SEXP savvy_TrRast_from_sparse__ffi(SEXP c_arg__sparse);
SEXP savvy_TrRast_from_values__ffi(SEXP c_arg__values, SEXP c_arg__rows, SEXP c_arg__cols, SEXP c_arg__bands, SEXP c_arg__gt, SEXP c_arg__crs, SEXP c_arg__has_nodata, SEXP c_arg__nodata, SEXP c_arg__names, SEXP c_arg__data_type);
SEXP savvy_TrRast_from_zarr_objects__ffi(SEXP c_arg__objs, SEXP c_arg__name, SEXP c_arg__key);
SEXP savvy_TrRast_geo_transform__ffi(SEXP self__);
SEXP savvy_TrRast_info_json__ffi(SEXP self__, SEXP c_arg__stats);
SEXP savvy_TrRast_is_lazy__ffi(SEXP self__);
SEXP savvy_TrRast_nodata__ffi(SEXP self__);
SEXP savvy_TrRast_open_bytes__ffi(SEXP c_arg__raw, SEXP c_arg__name, SEXP c_arg__lazy);
SEXP savvy_TrRast_open_path__ffi(SEXP c_arg__path, SEXP c_arg__lazy);
SEXP savvy_TrRast_overviews__ffi(SEXP self__);
SEXP savvy_TrRast_read_resampled__ffi(SEXP self__, SEXP c_arg__out_width, SEXP c_arg__out_height, SEXP c_arg__method, SEXP c_arg__bands);
SEXP savvy_TrRast_read_window__ffi(SEXP self__, SEXP c_arg__col_off, SEXP c_arg__row_off, SEXP c_arg__width, SEXP c_arg__height, SEXP c_arg__bands, SEXP c_arg__overview, SEXP c_arg__unscale);
SEXP savvy_TrRast_res__ffi(SEXP self__);
SEXP savvy_TrRast_source_path__ffi(SEXP self__);
SEXP savvy_TrRast_values__ffi(SEXP self__, SEXP c_arg__unscale);
SEXP savvy_TrRast_with_band_names__ffi(SEXP self__, SEXP c_arg__names);
SEXP savvy_TrRast_with_crs__ffi(SEXP self__, SEXP c_arg__crs);
SEXP savvy_TrRast_write_bytes__ffi(SEXP self__, SEXP c_arg__name, SEXP c_arg__driver, SEXP c_arg__compress, SEXP c_arg__cog, SEXP c_arg__tile_size, SEXP c_arg__overviews, SEXP c_arg__co_keys, SEXP c_arg__co_vals);
SEXP savvy_TrRast_write_path__ffi(SEXP self__, SEXP c_arg__path, SEXP c_arg__driver, SEXP c_arg__compress, SEXP c_arg__cog, SEXP c_arg__tile_size, SEXP c_arg__overviews, SEXP c_arg__co_keys, SEXP c_arg__co_vals);

// methods and associated functions for TrSparse
SEXP savvy_TrSparse_has_missing__ffi(SEXP self__);
SEXP savvy_TrSparse_insert__ffi(SEXP self__, SEXP c_arg__offset, SEXP c_arg__data);
SEXP savvy_TrSparse_len_bytes__ffi(SEXP self__);
SEXP savvy_TrSparse_missing_ranges__ffi(SEXP self__);
SEXP savvy_TrSparse_new__ffi(SEXP c_arg__len_bytes, SEXP c_arg__block_size);
SEXP savvy_TrSparse_stats__ffi(SEXP self__);
SEXP savvy_TrSparse_trim__ffi(SEXP self__, SEXP c_arg__max_bytes);

// methods and associated functions for TrSparseObjects
SEXP savvy_TrSparseObjects_has_missing__ffi(SEXP self__);
SEXP savvy_TrSparseObjects_insert__ffi(SEXP self__, SEXP c_arg__key, SEXP c_arg__kind, SEXP c_arg__offset, SEXP c_arg__length, SEXP c_arg__data);
SEXP savvy_TrSparseObjects_insert_missing__ffi(SEXP self__, SEXP c_arg__key, SEXP c_arg__kind, SEXP c_arg__offset, SEXP c_arg__length);
SEXP savvy_TrSparseObjects_missing_requests__ffi(SEXP self__);
SEXP savvy_TrSparseObjects_new__ffi(void);

// methods and associated functions for TrTiles
SEXP savvy_TrTiles_from_bytes__ffi(SEXP c_arg__raw);
SEXP savvy_TrTiles_from_sparse__ffi(SEXP c_arg__sparse);
SEXP savvy_TrTiles_info__ffi(SEXP self__);
SEXP savvy_TrTiles_open_path__ffi(SEXP c_arg__path);
SEXP savvy_TrTiles_tile__ffi(SEXP self__, SEXP c_arg__z, SEXP c_arg__x, SEXP c_arg__y);

// methods and associated functions for TrVect
SEXP savvy_TrVect_active_layer_name__ffi(SEXP self__);
SEXP savvy_TrVect_attributes_df__ffi(SEXP self__);
SEXP savvy_TrVect_crs_info__ffi(SEXP self__);
SEXP savvy_TrVect_dims__ffi(SEXP self__);
SEXP savvy_TrVect_driver_name__ffi(SEXP self__);
SEXP savvy_TrVect_extent__ffi(SEXP self__);
SEXP savvy_TrVect_field_names__ffi(SEXP self__);
SEXP savvy_TrVect_from_flatgeobuf_sparse__ffi(SEXP c_arg__sparse, SEXP c_arg__name, SEXP c_arg__bbox);
SEXP savvy_TrVect_from_text__ffi(SEXP c_arg__text, SEXP c_arg__name, SEXP c_arg__crs);
SEXP savvy_TrVect_from_wkb__ffi(SEXP c_arg__wkb_list, SEXP c_arg__col_names, SEXP c_arg__col_types, SEXP c_arg__cols_list, SEXP c_arg__crs, SEXP c_arg__layer_name);
SEXP savvy_TrVect_geom_type__ffi(SEXP self__);
SEXP savvy_TrVect_info_json__ffi(SEXP self__);
SEXP savvy_TrVect_layer_names__ffi(SEXP self__);
SEXP savvy_TrVect_open_bytes__ffi(SEXP c_arg__raw, SEXP c_arg__name, SEXP c_arg__layer, SEXP c_arg__bbox, SEXP c_arg__skip, SEXP c_arg__max_features);
SEXP savvy_TrVect_open_path__ffi(SEXP c_arg__path, SEXP c_arg__layer, SEXP c_arg__bbox, SEXP c_arg__skip, SEXP c_arg__max_features);
SEXP savvy_TrVect_point_xy__ffi(SEXP self__);
SEXP savvy_TrVect_reproject__ffi(SEXP self__, SEXP c_arg__target_crs);
SEXP savvy_TrVect_source_path__ffi(SEXP self__);
SEXP savvy_TrVect_subset_rows__ffi(SEXP self__, SEXP c_arg__indices_1based);
SEXP savvy_TrVect_with_active_layer__ffi(SEXP self__, SEXP c_arg__layer);
SEXP savvy_TrVect_with_crs__ffi(SEXP self__, SEXP c_arg__crs);
SEXP savvy_TrVect_wkb_list__ffi(SEXP self__);
SEXP savvy_TrVect_wkt_vec__ffi(SEXP self__);
SEXP savvy_TrVect_write_bytes__ffi(SEXP self__, SEXP c_arg__name, SEXP c_arg__driver);
SEXP savvy_TrVect_write_path__ffi(SEXP self__, SEXP c_arg__path, SEXP c_arg__driver, SEXP c_arg__co_keys, SEXP c_arg__co_vals, SEXP c_arg__all_layers);
