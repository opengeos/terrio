"""terrio: pure-Rust geospatial raster, vector and point cloud data I/O, for Python.

Read, write and convert rasters, vector datasets and point clouds (LAS, LAZ, COPC) in many
formats, local or remote, without GDAL::

    import terrio

    dem = terrio.open_raster("dem.tif")
    array = dem.read(1)  # numpy array, (rows, cols)

    countries = terrio.open_vector("countries.gpkg")
    layer = countries.layers[0]
    collection = layer.to_geojson()
    table = layer.to_arrow()  # Arrow PyCapsule interface: pyarrow.table(table)

    terrio.convert("countries.shp", "europe.gpkg", where="CONTINENT = 'Europe'")
    terrio.warp("dem.tif", "dem_4326.tif", t_srs="EPSG:4326", resampling="bilinear")

    points = terrio.read_points("lidar.copc.laz", bounds=(x0, y0, x1, y1), classes=[2])
    z = points["z"]  # numpy array
    dem = points.grid(1.0, stat="idw")  # a Raster
"""

import sys as _sys
from collections.abc import Iterator as _Iterator
from contextlib import contextmanager as _contextmanager
from typing import Any as _Any

from terrio._cancel import CancelToken, cancel_scope
from terrio._terrio import (
    ArrowArray,
    ArrowTable,
    DatasetIndex,
    FeatureStream,
    Geometry,
    GeoTiffWriter,
    Layer,
    MultidimArray,
    MultidimDataset,
    PipelineResult,
    PointChunks,
    PointCloud,
    PointCloudFile,
    PointCloudWriter,
    Raster,
    SpectralCube,
    VectorDataset,
    ZonalReducer,
    ZonalStream,
    __version__,
    add_overviews,
    allowed_drivers,
    append_points,
    as_features,
    attach_palette,
    blend,
    block_cache_max,
    buffer,
    build_emit_quality_mask,
    calc,
    check_coverage,
    check_dataset,
    check_drivers,
    check_geometry,
    clean_collar,
    clean_coverage,
    clear_block_cache,
    clear_http_cache,
    clear_path_specific_options,
    clip_vector,
    combine,
    compare,
    concat,
    concave_hull,
    config_options,
    confine_grid_search_paths,
    contour,
    convert,
    convert_points,
    convex_hull,
    create_raster,
    create_vector,
    dataset_copy,
    dataset_delete,
    dataset_files,
    dataset_rename,
    delete_overviews,
    dem,
    detect_hyperspectral_sensor,
    dissolve,
    drivers,
    edit_raster,
    edit_vector,
    enhance,
    enhance_luts,
    export_schema,
    fill_nodata,
    footprint,
    from_arrow,
    gdal_compat,
    get_path_specific_option,
    gpkg_repack,
    gpkg_repack_bytes,
    grid_points,
    identify,
    identify_drivers,
    import_interlis_gpkg,
    info,
    layer_algebra,
    lineref_coordinates,
    lineref_create,
    lineref_position,
    lineref_subline,
    list_crs,
    list_layers,
    make_point,
    make_valid,
    max_threads,
    merge_points,
    mosaic,
    mosaic_multidim,
    move_raster,
    nearblack,
    neighbors,
    network_stats,
    nodata_to_alpha,
    open,
    open_bytes,
    open_catalog,
    open_hyperspectral,
    open_multidim,
    open_points,
    open_raster,
    open_stream,
    open_vector,
    open_vrt,
    palette_to_rgb,
    pansharpen,
    parquet_create_metadata,
    pipeline,
    pixel_info,
    polygonize,
    proximity,
    raster_index,
    raster_tiles,
    rasterize,
    read_color_table,
    read_points,
    read_points_bytes,
    reclassify,
    refresh_overviews,
    register_grid,
    rename_layer,
    render,
    reset_network_stats,
    retile,
    rgb_to_palette,
    rpftoc_bytes,
    rpftoc_create,
    segmentize,
    set_allowed_drivers,
    set_block_cache_max,
    set_field_type,
    set_geom_type,
    set_grid_search_paths,
    set_max_threads,
    set_network_enabled,
    set_path_specific_option,
    sieve,
    simplify,
    simplify_coverage,
    simplify_wkb,
    singlepart,
    sort,
    sozip_create,
    sozip_list,
    sozip_optimize,
    sozip_validate,
    sql,
    swap_xy,
    transform_points,
    translate,
    unpack_emit_band_mask,
    unscale,
    update_raster,
    update_vector,
    validate_cog,
    validate_gpkg,
    vector_grid,
    vector_index,
    viewshed,
    vsi_copy,
    vsi_delete,
    vsi_list,
    vsi_move,
    vsi_read,
    vsi_stat,
    vsi_sync,
    vsi_write,
    warp,
    write_netcdf_groups,
    write_raster,
    write_vector,
    xyz,
    zonal_stats,
)
from terrio.errors import (
    CancelledError,
    CRSError,
    InternalError,
    InvalidArgumentError,
    InvalidDataError,
    NotFoundError,
    ResourceLimitError,
    TerrioError,
    TerrioIOError,
    UnsupportedError,
)

__all__ = [
    "add_overviews",
    "create_raster",
    "delete_overviews",
    "edit_raster",
    "move_raster",
    "refresh_overviews",
    "update_raster",
    "validate_cog",
    "validate_gpkg",
    "ArrowArray",
    "ArrowTable",
    "CRSError",
    "CancelToken",
    "CancelledError",
    "DatasetIndex",
    "FeatureStream",
    "GeoTiffWriter",
    "Geometry",
    "InternalError",
    "InvalidArgumentError",
    "InvalidDataError",
    "Layer",
    "MultidimArray",
    "MultidimDataset",
    "NotFoundError",
    "PipelineResult",
    "PointChunks",
    "PointCloud",
    "PointCloudFile",
    "PointCloudWriter",
    "Raster",
    "ResourceLimitError",
    "SpectralCube",
    "TerrioError",
    "TerrioIOError",
    "UnsupportedError",
    "VectorDataset",
    "ZonalReducer",
    "ZonalStream",
    "__version__",
    "allowed_drivers",
    "append_points",
    "as_features",
    "calc",
    "cancel_scope",
    "check_dataset",
    "check_coverage",
    "clean_coverage",
    "check_drivers",
    "clear_http_cache",
    "block_cache_max",
    "set_block_cache_max",
    "clear_block_cache",
    "clear_path_specific_options",
    "config_options",
    "combine",
    "concave_hull",
    "convex_hull",
    "compare",
    "concat",
    "clean_collar",
    "clip_vector",
    "layer_algebra",
    "dataset_copy",
    "dataset_delete",
    "dataset_files",
    "dataset_rename",
    "convert",
    "convert_points",
    "create_vector",
    "rename_layer",
    "edit_vector",
    "update_vector",
    "grid_points",
    "dem",
    "enhance",
    "enhance_luts",
    "drivers",
    "export_schema",
    "from_arrow",
    "get_path_specific_option",
    "gpkg_repack",
    "gpkg_repack_bytes",
    "identify",
    "identify_drivers",
    "import_interlis_gpkg",
    "info",
    "iter_features",
    "list_layers",
    "make_point",
    "max_threads",
    "merge_points",
    "mosaic",
    "network_stats",
    "nodata_to_alpha",
    "nearblack",
    "neighbors",
    "open",
    "open_bytes",
    "open_catalog",
    "open_hyperspectral",
    "detect_hyperspectral_sensor",
    "unpack_emit_band_mask",
    "build_emit_quality_mask",
    "open_points",
    "open_raster",
    "open_multidim",
    "mosaic_multidim",
    "open_vrt",
    "open_stream",
    "open_vector",
    "pansharpen",
    "pixel_info",
    "parquet_create_metadata",
    "partition",
    "pipeline",
    "polygonize",
    "proximity",
    "rasterize",
    "raster_index",
    "raster_tiles",
    "render",
    "rpftoc_create",
    "rpftoc_bytes",
    "retile",
    "vector_index",
    "read_points",
    "read_points_bytes",
    "reset_network_stats",
    "set_allowed_drivers",
    "set_path_specific_option",
    "reclassify",
    "segmentize",
    "set_geom_type",
    "set_field_type",
    "sieve",
    "simplify",
    "simplify_coverage",
    "simplify_wkb",
    "sort",
    "sozip_create",
    "sozip_list",
    "sozip_optimize",
    "sozip_validate",
    "sql",
    "swap_xy",
    "fill_nodata",
    "transform_points",
    "set_grid_search_paths",
    "set_max_threads",
    "confine_grid_search_paths",
    "register_grid",
    "set_network_enabled",
    "thread_limit",
    "list_crs",
    "translate",
    "vector_grid",
    "lineref_create",
    "lineref_position",
    "lineref_coordinates",
    "lineref_subline",
    "unscale",
    "blend",
    "buffer",
    "check_geometry",
    "contour",
    "dissolve",
    "footprint",
    "gdal_compat",
    "make_valid",
    "singlepart",
    "zonal_stats",
    "rgb_to_palette",
    "palette_to_rgb",
    "attach_palette",
    "read_color_table",
    "viewshed",
    "vsi_copy",
    "vsi_delete",
    "vsi_list",
    "vsi_move",
    "vsi_read",
    "vsi_stat",
    "vsi_sync",
    "vsi_write",
    "warp",
    "write_netcdf_groups",
    "write_raster",
    "write_vector",
    "xyz",
]

if _sys.platform == "emscripten":
    # Native filesystem partitioning is absent from the Pyodide extension.
    __all__ = [name for name in __all__ if name != "partition"]
else:
    from terrio._terrio import NetcdfWriter as NetcdfWriter
    from terrio._terrio import partition as partition

    __all__.append("NetcdfWriter")


def iter_features(
    path: str,
    layer: str | None = None,
    *,
    batch_size: int = 65536,
    bbox: tuple[float, float, float, float] | None = None,
) -> _Iterator[dict[str, _Any]]:
    """Iterates over the features of a vector layer, reading it a chunk at a time.

    The features come as GeoJSON-like dictionaries (the ``__geo_interface__`` of each
    feature), so that layers larger than memory can be processed feature by feature. See
    ``open_stream`` for the formats read as streams.

    Args:
        path: The dataset's path or URL.
        layer: The layer's name. By default, the first layer.
        batch_size: The most features read at a time.
        bbox: Only the features whose bounding box intersects this rectangle
            ``(min_x, min_y, max_x, max_y)``, in the layer's CRS (GeoPackage, GeoParquet and
            FlatGeobuf).

    Yields:
        dict: A GeoJSON ``Feature``: ``id``, ``geometry`` and ``properties``.

    Raises:
        InvalidArgumentError: If the dataset has no such layer.
    """
    for chunk in open_stream(path, layer, batch_size=batch_size, bbox=bbox):
        yield from chunk.__geo_interface__["features"]


@_contextmanager
def thread_limit(threads: int) -> _Iterator[None]:
    """Limits the native worker threads used by terrio operations in this block.

    Applies only to the calling thread and composes with nested ``thread_limit`` blocks
    and any process-wide cap set by ``set_max_threads`` by taking the minimum. The
    previous limit is always restored on exit, including after exceptions.

    Args:
        threads: Maximum number of worker threads (at least 1).

    Yields:
        None

    Raises:
        InvalidArgumentError: If ``threads`` is not a positive integer.
    """
    from terrio import _terrio

    previous = _terrio._enter_thread_limit(threads)
    try:
        yield
    finally:
        _terrio._exit_thread_limit(previous)
