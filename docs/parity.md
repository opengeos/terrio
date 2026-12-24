# Binding parity: what core, Python, JavaScript and R each expose

This is the crosswalk of terrio's operations across core and its bindings, kept current by
[`scripts/check_binding_parity.py`](../scripts/check_binding_parity.py), which CI runs: a pull
request that adds an export without adding it here fails. Read from `main` at `c3a59fea`. The
decisions this table feeds (which operations each binding should have, whether GDAL's defaults
win, naming, and the rest) are tracked in issue #2272; this page records where things stand.

terrio's operations live in core and are exposed through Python, JavaScript and R. The bindings were built at different times, so they differ in which operations they have, what the options are called, and in some cases what the same call does. This page is for agreeing what kind of parity we want, and for keeping one table of what exists where. It flags differences; it does not propose changes to Python or JS.

It covers all the bindings. Related trackers: #1945 for work inside the R package, #1739 for differences from GDAL and PROJ (including options that drivers drop silently), and #2230 for memory use in core and the CLI.

## Where things stand

The crosswalk below has 117 operations:

- 31 are in Python, JS and R.
- 75 are in Python and JS but not R.
- 5 are in Python and R but not JS.
- 6 are in one binding only.

## Kinds of parity

Each of these can be decided separately.

1. **Operations.** Is every core operation available in every binding, except where the host rules it out (for example, network settings in a browser)?
2. **Options.** When a binding has an operation, does it have all the options core has?
3. **Behavior.** Do the same input and options give the same pixels, values and nodata, including when options are left at their defaults? When a default differs from GDAL's, does GDAL's win?
4. **Errors.** Is an option that cannot take effect reported, or ignored?
5. **Names.** Does one concept have one name, written in each language's case style, or does each binding keep its own names with a published mapping?
6. **Efficiency.** When core can read an operation's input by window or stream its output, does each binding use that path? For JS this means windowed reads, since it does not write files.

Not part of parity: return types that suit the language (a `data.frame`, a NumPy array, a typed array), counting from 0 or 1, writing files from JS, and the S3 methods of base generics the R package registers (`dim`, `names`, `as.array`, `aperm`...), which `NAMESPACE` declares with `S3method`, not `export`.

## Names

Core and R mostly use long names. Python and JS mostly use GDAL's flags. No binding is fully consistent, and neither is core. Core's names are the preferred reference, because every binding maps to them.

| Concept | Core | Python | JS | R |
|---|---|---|---|---|
| Target CRS | `dst_srs` | `t_srs`; `dst_crs` in `transform_points` | `tSrs` | `dst_crs` |
| Source CRS | `src_srs` | `s_srs`; `src_crs` in `transform_points` | `sSrs` | `src_crs` |
| Resolution | `resolution` | `tr` | `tr` | `res` |
| Extent | `extent` | `te`; `bbox` in clips | `te`; `bbox` in clips | `ext` |
| CRS of the extent | `extent_srs` | `te_srs`; `bbox_crs` in clips | `teSrs` | `ext_crs` |
| Size in pixels | `size` | `ts`; `outsize` in `translate` | `ts`; `outsize` in `translate` | `size` |
| Align to the resolution | `target_aligned_pixels`; `target_aligned` in rasterize | `tap` | `tap` | `target_aligned_pixels` |
| Source nodata | `src_nodata` | `srcnodata` | `srcNodata` | `src_nodata` |
| Output nodata | `dst_nodata` | `dstnodata` | `dstNodata` | `dst_nodata` |
| Output data type | `output_type`; `data_type` in rasterize | `ot` | `ot` | `datatype` |
| Error threshold | `error_threshold` | `et` | `et` | `error_threshold` |
| Assigned CRS | `assign_srs` | `a_srs` | `aSrs` | `crs` |
| Slope in percent | `slope_percent` | `percent` | `percent` | `percent` |
| Output format | `driver` | `driver` in write functions, `format` in operations | `format` | `driver` in write functions, `format` in operations |
| Compression | `compression` | `compress` | `compress` | `compress` |
| Creation options | `creation_options` | `options` | `creationOptions` | `creation_options` in write functions, `options` in operations |

## Known behavior differences

Flagged for a decision on each: change it, or document it as intended.

- **Zonal statistics with no bands given.** R summarizes every band, as `gdal raster zonal-stats` 3.13.3 does. Python, JS and the CLI summarize band 1. ([R](https://github.com/opengeos/terrio/blob/cd42db5872a8cd50cf255193c581bbb6a686d37f/r/R/ops.R#L462), [Python](https://github.com/opengeos/terrio/blob/cd42db5872a8cd50cf255193c581bbb6a686d37f/python/src/analysis.rs#L194), [JS](https://github.com/opengeos/terrio/blob/cd42db5872a8cd50cf255193c581bbb6a686d37f/js/src/analysis.rs#L231))
- **`dem` options for another product.** Python and JS ignore them: `dem(r, "hillshade", percent=True)` gives the same pixels as without `percent`. R raises an error. ([Python](https://github.com/opengeos/terrio/blob/cd42db5872a8cd50cf255193c581bbb6a686d37f/python/src/terrain.rs#L86), [JS](https://github.com/opengeos/terrio/blob/cd42db5872a8cd50cf255193c581bbb6a686d37f/js/src/ops.rs#L817))
- **Warp options passed as `wo`.** Python uses `SOURCE_EXTRA` and `SAMPLE_STEPS` and ignores other keys, as its documentation says. That includes `CUTLINE_ALL_TOUCHED`, which the CLI honors. The CLI warns about keys it ignores, and R raises an error. ([Python](https://github.com/opengeos/terrio/blob/cd42db5872a8cd50cf255193c581bbb6a686d37f/python/src/ops.rs#L1917-L1922))
- **All-touched cutlines.** JS `warp` has no such option; core, Python, R and the CLI do.
- **`snap` for bounding-box clips (low priority).** Core and R have it; Python, JS and the CLI do not. To go on the roadmap.
- **Raster clip in JS.** On the roadmap ("Raster clipping as `gdal raster clip`").

Differences to document for people who switch bindings:

- Polygon clips: Python `clip_raster` masks and keeps touched pixels. `tr_clip()` crops to the extent, and with `mask = TRUE` keeps pixel centers.
- Pixel reads: `tr_read()` applies scale and offset and returns nodata as `NA`. Python and JS return stored values.
- Opening: `tr_raster()` is lazy by default. Python `open_raster()` reads the whole raster unless `lazy=True`.
- Points that cannot be transformed: R gives `NA`, Python raises unless `errcheck=False`, JS throws.
- An existing `dst`: Python replaces it, R needs `overwrite = TRUE`.
- Values at points: `tr_sample()` returns a `data.frame`. `pixel_info` and `pixelInfo` return a report, GeoJSON by default.

## Reading and memory

Read from the code, not measured. #2230 tracks the operations whose memory use grows with the data in core and the CLI. This section is about whether the bindings use what core has.

Core has a windowed or streaming function that these do not use:

- `neighbors`, `enhance` and `calc`: Python and JS read the whole input. Python does so with `dst` too, where the CLI streams.
- `fill_nodata`: Python and JS read every band. The CLI reads only the one being filled.
- `rasterize`: Python loads all the features before burning, also from a file. The CLI burns them as it reads them (#2269). Python also reads all the pixels of `like`, where only its grid is needed.
- `dem`: JS reads the whole input.

For `polygonize`, `sieve`, `proximity` and `viewshed`, core itself takes a whole raster, so every binding that has them reads it whole.

## Crosswalk

Every public top-level Python function, JS export and R export at `cd42db58` appears here, apart from error classes, `takeWarnings` and JS worker internals. "None" means no dedicated function; a known workaround is in brackets. Object methods are listed only where they stand for an operation. An empty core cell means no single core function was matched. Rows match by purpose: options and results were compared only for the operations named above.

<details>
<summary>Open and inspect (17)</summary>

| Operation | Core | Python | JS | R |
|---|---|---|---|---|
| Open a raster | `open_raster_lazy` | `open_raster`, `open`, `Raster` | `open`, `openUrl`, `RemoteDataset`, `Dataset` | `tr_raster` |
| Open a vector | `open_vector` | `open_vector`, `VectorDataset`, `Layer` | `openVector`, `fromGeoJSON`, `Dataset` | `tr_vector` |
| Open from bytes | `memory::open_whole_bytes`, `memory::open_raster_lazy_bytes` | `open_bytes`, `Raster` | `open`, `Dataset` | `tr_open_bytes` |
| Open VRT XML with its sources | `vrt::open_supplied` | `open_vrt` | `openVrt` | none |
| Open a stream of features |  | `open_stream`, `iter_features`, `FeatureStream` | none | none |
| Open an OGC API Features source |  | `open_vector` | `openOapif` | `tr_vector` |
| Open a catalog or list a directory of URLs | `catalog::open` | `open_catalog` | `openCatalog`, `listUrl` | none |
| Dataset report | `info` | `info` | `Dataset.info` | `tr_info` |
| Identify a format | `inspection::identify` | `identify`, `identify_drivers` | `identify` | none |
| List formats | `formats::all_drivers` | `drivers` | `drivers` | `tr_drivers` |
| Limit the formats used | `formats::set_allowed_drivers`, `formats::check_drivers` | `allowed_drivers`, `set_allowed_drivers`, `check_drivers` | none | none |
| List vector layers | `list_layers` | `list_layers`, `VectorDataset.layer_names` | `Dataset.layerNames` | `tr_list_layers` |
| Check a dataset | `check::check_path` | `check_dataset` | `checkDataset` | none |
| Validate a COG | `validate_cog` | `validate_cog` | `validateCog` | `tr_validate_cog` |
| Bounds, resolution, CRS |  | `Raster.bounds`, `Raster.res`, `Raster.crs` | `Dataset.transform`, `Dataset.crs` | `tr_bounds`, `tr_res`, `tr_crs` |
| Assign a CRS without reprojecting | `assign_crs` | none | none | `tr_assign_crs` |
| List overviews |  | `Raster.overviews` | `Dataset.overviews` | `tr_overviews` |

</details>

<details>
<summary>Read and write (11)</summary>

| Operation | Core | Python | JS | R |
|---|---|---|---|---|
| Read pixels | `read_window` | `Raster.read` | `Dataset.readBand` | `tr_read`, `tr_read_window` |
| Read resampled to another size | `read_resampled` | `Raster.read_resampled` | `Dataset.readResampled` | none |
| Raster from an array |  | `Raster.from_array` | `rasterFromArray` | `tr_raster` |
| Write a raster | `write_raster_dataset` | `write_raster`, `Raster.write`, `Raster.to_bytes` | `Dataset.toBytes` | `tr_write_raster`, `tr_write`, `tr_to_bytes` |
| Write a vector | `write_vector_with_mode` | `write_vector`, `Layer.write`, `Layer.to_bytes` | `Dataset.toBytes` | `tr_write_vector`, `tr_write`, `tr_to_bytes` |
| Write a GeoTIFF in parts |  | `GeoTiffWriter` | none | none |
| Convert a file to another format | `stream::convert` | `convert` | `Dataset.toBytes` | `tr_write` |
| Arrow exchange | `to_ipc_stream` | `from_arrow`, `Layer.to_arrow`, `ArrowTable`, `ArrowArray` | `fromArrowIPC`, `Dataset.toArrowIPC` | `tr_from_arrow`, `tr_to_arrow` |
| Features as GeoJSON |  | `Layer.to_geojson` | `features`, `Dataset.toGeoJSON` | none |
| Write NetCDF groups | `write_netcdf_groups` | `write_netcdf_groups`, `NetcdfWriter` | `NetcdfGroups` | none |
| Convert to and from host packages |  | `Layer.to_geopandas` | none | `as_terrio`, `as_terra`, `as_sf` |

</details>

<details>
<summary>Raster operations (31)</summary>

| Operation | Core | Python | JS | R |
|---|---|---|---|---|
| Reproject or resample | `warp`, `warp_to_path` | `warp` | `warp` | `tr_warp` |
| Convert, subset or rescale | `translate` | `translate` | `translate` | none |
| Clip a raster | `clip_lazy` | `clip_raster` | none (`translate` window, or `warp` cutline) | `tr_clip` |
| Mosaic | `mosaic`, `build_vrt` | `mosaic` | `mosaic` | none |
| Raster algebra | `calc`, `calc_to_path` | `calc` | `calc` | none (arithmetic on `tr_read()`, then `tr_raster()`) |
| Terrain products | `dem` | `dem` | `dem` | `tr_dem` |
| Contours | `contour` | `contour` | `contour` | `tr_contour` |
| Rasterize | `rasterize`, `rasterize_stream` | `rasterize` | `rasterize` | `tr_rasterize` |
| Polygonize | `polygonize` | `polygonize` | `polygonize` | none |
| Zonal statistics | `zonal_stats` | `zonal_stats` | `zonalStats` | `tr_zonal_stats` |
| Zonal statistics from arrays |  | `ZonalReducer`, `ZonalStream` | `ZonalReducer`, `ZonalStream` | none |
| Query pixels | `pixel_info` | `pixel_info` | `pixelInfo` | `tr_sample` |
| Fill nodata | `fill_nodata`, `fill_nodata_lazy` | `fill_nodata` | `fillNodata` | none |
| Interpolate missing pixels | `interpolate_na` | `interpolate_na` | `interpolateNa` | `tr_interpolate_na` |
| Proximity | `proximity` | `proximity` | `proximity` | none |
| Sieve | `sieve` | `sieve` | `sieve` | none |
| Reclassify | `reclassify` | `reclassify` | `reclassify` | none |
| Focal statistics | `neighbors` | `neighbors` | `neighbors` | none |
| Viewshed | `viewshed` | `viewshed` | `viewshed` | none |
| Footprint | `footprint` | `footprint` | `footprint` | none |
| Apply scale and offset | `unscale` | `unscale` | `unscale` | none |
| Nodata to alpha | `nodata_to_alpha` | `nodata_to_alpha` | `nodataToAlpha` | none |
| Clean collar | `nearblack` | `nearblack`, `clean_collar` | `nearblack`, `cleanCollar` | none |
| Pansharpen | `pansharpen` | `pansharpen` | `pansharpen`, `pansharpenVrt` | none |
| Blend | `blend` | `blend` | `blend` | none |
| Enhance contrast | `enhance` | `enhance`, `enhance_luts` | `enhance`, `enhanceLuts` | none |
| Palettes | `attach_palette`, `rgb_to_palette`, `palette_to_rgb` | `attach_palette`, `rgb_to_palette`, `palette_to_rgb`, `read_color_table` | `attachPalette`, `rgbToPalette`, `paletteToRgb`, `readColorTable` | none |
| Render to an image | `render_raster` | `render` | `render`, `renderPng` | none |
| Pixels as XYZ text | `write_xyz` | `xyz` | `xyz` | none |
| Compare datasets | `compare` | `compare` | `compare` | none |
| Raster to point or pixel features | `as_features` | `as_features` | `asFeatures` | none |

</details>

<details>
<summary>Raster editing, tiles and indexes (9)</summary>

| Operation | Core | Python | JS | R |
|---|---|---|---|---|
| Create a raster | `create_raster` | `create_raster` | `createRaster` | none |
| Edit raster metadata | `edit_raster` | `edit_raster` | `editRaster` | none |
| Move a raster on its grid | `move_raster` | `move_raster` | `moveRaster` | none |
| Update a raster in place | `update_raster` | `update_raster` | `updateRaster` | none |
| Add, refresh or delete overviews | `add_overviews`, `refresh_overviews`, `delete_overviews` | `add_overviews`, `refresh_overviews`, `delete_overviews` | `addOverviews`, `refreshOverviews`, `deleteOverviews` | none |
| Tile a raster | `raster_tile::plan`, `raster_tile::to_directory` | `raster_tiles` | `rasterTiles`, `planRasterTiles` | none |
| Retile | `raster_retile::plan`, `raster_retile::to_directory` | `retile` | `retile`, `planRetile` | none |
| Raster and vector indexes | `raster_index`, `vector_index` | `raster_index`, `vector_index`, `DatasetIndex` | `rasterIndex`, `vectorIndex`, `DatasetIndex` | none |
| RPF table of contents | `rpftoc::create` | `rpftoc_create`, `rpftoc_bytes` | `rpftocCreate` | none |

</details>

<details>
<summary>Vector operations (22)</summary>

| Operation | Core | Python | JS | R |
|---|---|---|---|---|
| SQL | `query` | `sql` | `sql` | none |
| Clip a vector | `clip` | `clip_vector` | `clipVector` | none |
| Reproject a layer | `vector::reproject_layer` | `Layer.to_crs` | none (`Dataset.toBytes` with `tSrs`, then `open`) | `tr_to_crs` |
| Buffer | `buffer` | `buffer` | `buffer` | none |
| Dissolve | `dissolve` | `dissolve` | `dissolve` | none |
| Overlay two layers | `layer_algebra` | `layer_algebra` | `layerAlgebra` | none |
| Check and repair geometry | `validity`, `make_valid` | `check_geometry`, `make_valid` | `checkGeometry`, `makeValid` | none |
| Simplify | `simplify_preserve_topology` | `simplify`, `simplify_wkb` | `simplify`, `simplifyWkb` | none |
| Segmentize | `segmentize` | `segmentize` | `segmentize` | none |
| Hulls | `convex_hull`, `concave_hull` | `convex_hull`, `concave_hull` | `convexHull`, `concaveHull` | none |
| Coverage tools | `check_coverage`, `clean_coverage`, `simplify_coverage` | `check_coverage`, `clean_coverage`, `simplify_coverage` | `checkCoverage`, `cleanCoverage`, `simplifyCoverage` | none |
| Combine or split parts | `combine`, `singleparts` | `combine`, `singlepart` | `combine`, `singlepart` | none |
| Swap x and y | `swap_xy` | `swap_xy` | `swapXy` | none |
| Points from columns | `make_point` | `make_point` | `makePoint` | none |
| Points to a grid | `vector_grid`, `grid_points` | `vector_grid`, `grid_points` | `vectorGrid` | none |
| Linear referencing | `create_reference`, `position`, `coordinates`, `subline` | `lineref_create`, `lineref_position`, `lineref_coordinates`, `lineref_subline` | `linerefCreate`, `linerefPosition`, `linerefCoordinates`, `linerefSubline` | none |
| Concatenate layers | `concat` | `concat` | `concat` | none |
| Partition a layer | `partition` | `partition` | `partition` | none |
| Sort features | `sort` | `sort` | `sort` | none |
| Create a vector or export its schema | `create`, `export_schema` | `create_vector`, `export_schema` | `createVector`, `exportSchema` | none |
| Edit or update a vector | `edit_layers`, `update` | `edit_vector`, `update_vector`, `rename_layer`, `set_field_type`, `set_geom_type` | `editVector`, `updateVector`, `renameLayer`, `setFieldType`, `setGeomType` | none |
| INTERLIS to GeoPackage |  | `import_interlis_gpkg` | `importInterlisGpkg` | none |

</details>

<details>
<summary>Coordinate reference systems and geometry (7)</summary>

| Operation | Core | Python | JS | R |
|---|---|---|---|---|
| Transform points | `crs::transform`, `crs::transform_3d` | `transform_points`, `Transformer` | `transformPoints` | `tr_transform_points` |
| Transform bounds | `crs::transform_bounds` | `rio.warp.transform_bounds` | none | none |
| Describe or compare a CRS |  | `Raster.crs_wkt`, `rio.crs.CRS` | `describeCrs`, `crsEquals`, `crsToProj4`, `crsToProj4Gdal`, `crsToProjjson`, `crsToWkt1Strict` | `tr_crs` |
| List CRSs | `crs::list_crs` | `list_crs` | `listCrs` | none |
| Register or locate shift grids | `crs::register_grid`, `crs::set_grid_search_paths` | `register_grid`, `set_grid_search_paths`, `confine_grid_search_paths`, `set_network_enabled` | `registerGrid` | none |
| Single geometries |  | `Geometry`, `reproject_wkb`, `force_to_wkb`, `to_multi_wkb`, `to_single_wkb`, `to_curve_wkb`, `to_linear_wkb`, `is_curved_wkb`, `wkb_bounds` | `Geometry` | none |
| Geometry encodings |  | `wkb_to_geojson`, `geojson_to_wkb`, `wkb_to_gml`, `gml_to_wkb`, `wkb_to_ewkb` | `Geometry` | none |

</details>

<details>
<summary>Multidimensional data (5)</summary>

| Operation | Core | Python | JS | R |
|---|---|---|---|---|
| Open | `multidim::open` | `open_multidim`, `MultidimDataset` | `openMultidim`, `openZarr`, `MultidimDataset` | `tr_multidim` |
| List groups and arrays |  | `MultidimDataset.group_paths`, `MultidimDataset.array_paths` | `MultidimDataset.arrayPaths` | `tr_groups`, `tr_arrays` |
| Select, slice and transpose | `multidim::isel`, `multidim::slice` | `MultidimArray.isel`, `MultidimArray.slice`, `MultidimArray.transpose`, `MultidimArray` | `MultidimArray.isel`, `MultidimArray.slice`, `MultidimArray.transpose`, `MultidimArray` | `tr_isel`, `tr_slice` |
| Mosaic a multidimensional dataset | `multidim::mosaic` | `mosaic_multidim` | `mosaicMultidim` | none |
| Write a Zarr store | `multidim::to_zarr_store` | `MultidimDataset.to_zarr_store` | `MultidimDataset.toZarrStore` | `tr_to_zarr_store` |

</details>

<details>
<summary>Point clouds and hyperspectral (2)</summary>

| Operation | Core | Python | JS | R |
|---|---|---|---|---|
| Point clouds | `pointcloud::open_points`, `pointcloud::read_points` | `open_points`, `read_points`, `read_points_bytes`, `convert_points`, `merge_points`, `append_points`, `PointCloud`, `PointCloudFile`, `PointCloudWriter`, `PointChunks` | `openPoints`, `readPoints`, `pointsFromArrays`, `PointCloud`, `PointCloudFile` | none |
| Hyperspectral | `hyperspectral::open` | `open_hyperspectral`, `detect_hyperspectral_sensor`, `build_emit_quality_mask`, `unpack_emit_band_mask`, `SpectralCube` | `openHyperspectral`, `SpectralCube` | none |

</details>

<details>
<summary>Files, containers and workflow (6)</summary>

| Operation | Core | Python | JS | R |
|---|---|---|---|---|
| Copy, delete, list or rename dataset files | `dataset_files::copy` | `dataset_copy`, `dataset_delete`, `dataset_files`, `dataset_rename` | `datasetCopy`, `datasetDelete`, `datasetFiles`, `datasetRename` | none |
| Virtual file systems | `vsi::copy` | `vsi_copy`, `vsi_delete`, `vsi_list`, `vsi_move`, `vsi_read`, `vsi_stat`, `vsi_sync`, `vsi_write` | `vsiCopy`, `vsiDelete`, `vsiList`, `vsiMove`, `vsiRead`, `vsiStat`, `vsiSync`, `vsiWrite` | none |
| GeoPackage maintenance | `gpkg_maintenance::repack`, `validate_gpkg` | `validate_gpkg`, `gpkg_repack`, `gpkg_repack_bytes`, `open_gpkg_tables`, `GpkgTables`, `StoredRows` | `validateGpkg`, `validateGpkgPath`, `gpkgRepack`, `gpkgRepackBytes`, `GpkgTables`, `StoredRows` | none |
| Seekable ZIP |  | `sozip_create`, `sozip_list`, `sozip_optimize`, `sozip_validate` | `sozipCreate`, `sozipList`, `sozipOptimize`, `sozipValidate` | none |
| Parquet metadata file | `parquet_metadata::create` | `parquet_create_metadata` | `parquetCreateMetadata` | none |
| Pipelines |  | `pipeline`, `PipelineResult` | `pipeline`, `PipelineResult` | none |

</details>

<details>
<summary>Settings (7)</summary>

| Operation | Core | Python | JS | R |
|---|---|---|---|---|
| Threads | `max_threads`, `set_max_threads` | `max_threads`, `set_max_threads`, `thread_limit` | `initThreadPool` | `tr_max_threads`, `tr_set_max_threads` |
| Network access and cache | `http::fetch_stats`, `http::clear_cache` | `network_stats`, `reset_network_stats`, `clear_http_cache` | none | `tr_network_stats`, `tr_reset_network_stats`, `tr_clear_http_cache` |
| Per-path options | `http::set_path_specific_option` | `get_path_specific_option`, `set_path_specific_option`, `clear_path_specific_options` | none | `tr_get_path_specific_option`, `tr_set_path_specific_option`, `tr_clear_path_specific_options` |
| Configuration options | `config::thread_options` | `config_options`, `gdal_compat` | `pushConfig`, `popConfig` | none |
| Block cache | `block_cache::max_bytes`, `block_cache::clear` | `block_cache_max`, `set_block_cache_max`, `clear_block_cache` | `blockCacheMax`, `setBlockCacheMax`, `clearBlockCache` | none |
| Cancel an operation |  | `CancelToken`, `cancel_scope` | none | none |
| Version |  | `__version__` | `version` | `tr_version` |

</details>
