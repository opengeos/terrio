"""Type stubs for the `terrio._terrio` extension module."""

import os
from collections.abc import Callable, Iterable, Iterator, Mapping, Sequence
from typing import Any, Literal, Protocol, TypeAlias, TypedDict, final, overload

import numpy as np
from numpy.typing import ArrayLike, DTypeLike, NDArray

# PyO3 sets `__all__` to the names added to the module.
__all__ = [
    "PipelineResult",
    "pipeline",
    "create_raster",
    "edit_raster",
    "move_raster",
    "add_overviews",
    "delete_overviews",
    "refresh_overviews",
    "update_raster",
    "validate_cog",
    "validate_stac",
    "create_stac_pointcloud",
    "create_stac_raster",
    "validate_gpkg",
    "check_dataset",
    "identify",
    "dataset_copy",
    "dataset_delete",
    "dataset_files",
    "dataset_rename",
    "__version__",
    "gpkg_repack",
    "gpkg_repack_bytes",
    "import_interlis_gpkg",
    "GpkgTables",
    "StoredRows",
    "open_gpkg_tables",
    "Raster",
    "GeoTiffWriter",
    "Geometry",
    "Layer",
    "VectorDataset",
    "ArrowArray",
    "ArrowTable",
    "from_arrow",
    "open",
    "open_raster",
    "open_catalog",
    "open_vrt",
    "open_vector",
    "open_bytes",
    "list_layers",
    "info",
    "drivers",
    "write_raster",
    "write_netcdf_groups",
    "write_vector",
    "_geojson_crs_name",
    "convert",
    "sql",
    "clip_raster",
    "clip_vector",
    "layer_algebra",
    "spatial_join",
    "rasterize",
    "raster_index",
    "raster_tiles",
    "rpftoc_create",
    "rpftoc_bytes",
    "retile",
    "vector_index",
    "DatasetIndex",
    "pansharpen",
    "polygonize",
    "transform_points",
    "transform_bounds",
    "default_grid_search_paths",
    "set_grid_search_paths",
    "confine_grid_search_paths",
    "register_grid",
    "reset_grid_cache",
    "set_network_enabled",
    "list_crs",
    "translate",
    "warp",
    "mosaic",
    "MultidimDataset",
    "NetcdfWriter",
    "MultidimArray",
    "open_multidim",
    "mosaic_multidim",
    "SpectralCube",
    "open_hyperspectral",
    "detect_hyperspectral_sensor",
    "unpack_emit_band_mask",
    "build_emit_quality_mask",
    "dem",
    "calc",
    "proximity",
    "viewshed",
    "vector_grid",
    "lineref_create",
    "lineref_position",
    "lineref_coordinates",
    "lineref_subline",
    "sieve",
    "fill_nodata",
    "interpolate_na",
    "compare",
    "pixel_info",
    "xyz",
    "neighbors",
    "nearblack",
    "clean_collar",
    "enhance",
    "enhance_luts",
    "unscale",
    "blend",
    "buffer",
    "centroid",
    "check_geometry",
    "clean",
    "contour",
    "dissolve",
    "footprint",
    "make_valid",
    "overlay",
    "sample",
    "singlepart",
    "vertices",
    "zonal_stats",
    "ZonalReducer",
    "ZonalStream",
    "rgb_to_palette",
    "palette_to_rgb",
    "attach_palette",
    "render",
    "read_color_table",
    "nodata_to_alpha",
    "reclassify",
    "as_features",
    "PointCloud",
    "PointCloudFile",
    "PointChunks",
    "PointCloudWriter",
    "grid_points",
    "open_points",
    "read_points",
    "read_points_bytes",
    "convert_points",
    "merge_points",
    "append_points",
    "build_vpc",
    "tiff_tags",
    "tiff_infers_cog_layout",
    "gdal_compat",
    "crs_info",
    "proj_boolean_parameters",
    "crs_to_projjson",
    "crs_to_proj4",
    "crs_to_proj4_gdal",
    "crs_to_wkt1_strict",
    "crs_equals",
    "suggested_grid",
    "warped_vrt_type",
    "gcp_transform",
    "write_copy_vrt",
    "RpcTransformer",
    "Transformer",
    "FeatureStream",
    "open_stream",
    "check_coverage",
    "clean_coverage",
    "simplify",
    "simplify_wkb",
    "gml_to_wkb",
    "wkb_to_gml",
    "geojson_to_wkb",
    "wkb_to_geojson",
    "reproject_wkb",
    "to_linear_wkb",
    "to_curve_wkb",
    "is_curved_wkb",
    "wkb_bounds",
    "to_multi_wkb",
    "to_single_wkb",
    "force_to_wkb",
    "wkb_to_ewkb",
    "simplify_coverage",
    "segmentize",
    "convex_hull",
    "concave_hull",
    "swap_xy",
    "set_geom_type",
    "combine",
    "sort",
    "vsi_list",
    "vsi_stat",
    "vsi_read",
    "vsi_write",
    "sozip_create",
    "sozip_list",
    "sozip_optimize",
    "sozip_validate",
    "vsi_copy",
    "vsi_delete",
    "vsi_move",
    "vsi_sync",
    "concat",
    "parquet_create_metadata",
    "partition",
    "set_field_type",
    "make_point",
    "export_schema",
    "create_vector",
    "rename_layer",
    "edit_vector",
    "update_vector",
    "cli_main",
    "CogWriter",
    "ZarrWriter",
    "_panic_for_tests",
    "_interpolate_na",
    "_nearest_valid",
    "_redact_diagnostic_location",
    "_ensure_local_output",
    "usable_memory",
    "_set_http_retry_logger",
    "_redact_diagnostic_location",
    "_set_warp_nodata_logger",
    "_polygons_from_cf",
    "_polygons_to_cf",
    "RegionWarp",
    "_check_sum_window",
    "_window_converts",
    "_SUM_AUTO_OVERVIEW",
    "config_push",
    "config_pop",
    "config_get",
    "sidecars_disabled",
    "set_path_specific_option",
    "clear_path_specific_options",
    "get_path_specific_option",
    "set_allowed_drivers",
    "allowed_drivers",
    "check_drivers",
    "canonical_driver_name",
    "identify_drivers",
    "vector_byte_extension",
    "network_stats",
    "reset_network_stats",
    "clear_http_cache",
    "block_cache_max",
    "set_block_cache_max",
    "clear_block_cache",
    "config_options",
    "set_max_threads",
    "max_threads",
    "_enter_thread_limit",
    "_exit_thread_limit",
    "_scoped_thread_limit",
    "pyogrio_read",
    "resampled_region",
    "resampled_read",
    "crs_projjson",
    "CancelToken",
    "_CancelScope",
]

__version__: str
_SUM_AUTO_OVERVIEW: bool

class _SupportsToDictRecords(Protocol):
    # A pandas DataFrame of labelled rows, read as `to_dict("records")`.
    def to_dict(self, orient: Literal["records"]) -> Any: ...

class _SupportsGeoInterface(Protocol):
    @property
    def __geo_interface__(self) -> Any: ...

# The Arrow PyCapsule interface: pyarrow tables, record batches and readers, Polars data frames,
# `GeoDataFrame.to_arrow()`, GDAL layers...
class _ArrowStreamExportable(Protocol):
    def __arrow_c_stream__(self, requested_schema: object | None = None) -> object: ...

class _ArrowArrayExportable(Protocol):
    def __arrow_c_array__(
        self, requested_schema: object | None = None
    ) -> tuple[object, object]: ...

_ArrowData: TypeAlias = _ArrowStreamExportable | _ArrowArrayExportable
_GeometryEncoding: TypeAlias = Literal["wkb", "geoarrow"]
_CoordinateLayout: TypeAlias = Literal["separated", "interleaved"]

_Nodata: TypeAlias = float | Sequence[float] | str
_Bounds: TypeAlias = tuple[float, float, float, float]
_Bounds3D: TypeAlias = tuple[float, float, float, float, float, float]
_Window: TypeAlias = tuple[int, int, int, int]
_XYZ: TypeAlias = tuple[float, float, float]

@final
class GeoTiffWriter:
    def __new__(
        cls,
        path: str,
        width: int,
        height: int,
        count: int,
        dtype: str,
        transform: Sequence[float],
        crs: str | None = None,
        nodata: float | None = None,
        metadata: Mapping[str, Any] | Sequence[tuple[Any, Any]] | None = None,
        *,
        compress: str | None = None,
        tile_size: int | None = None,
        bigtiff: bool = False,
        options: Mapping[str, str] | None = None,
        band_metadata: Sequence[Mapping[str, Any]] | None = None,
        colormap: Sequence[tuple[int, int, int, int]] | None = None,
        gcps: Sequence[tuple[float, float, float, float, float]] | None = None,
        rpc: Sequence[float] | None = None,
        mask: bool = False,
    ) -> GeoTiffWriter: ...
    @property
    def rows_written(self) -> int: ...
    @property
    def block_shape(self) -> tuple[int, int]: ...
    @property
    def planes(self) -> int: ...
    def write(self, array: NDArray[Any], mask: NDArray[Any] | None = None) -> None: ...
    def write_fill(self, rows: int, mask: NDArray[Any] | None = None) -> None: ...
    def write_block_row(
        self,
        blocks: Sequence[tuple[int, int, NDArray[Any]]],
        mask: NDArray[Any] | None = None,
    ) -> None: ...
    def close(self) -> None: ...
    def _discard(self) -> None: ...
    def _replace_header(
        self,
        transform: Sequence[float],
        crs: str | None = None,
        nodata: float | None = None,
        metadata: Mapping[str, Any] | Sequence[tuple[Any, Any]] | None = None,
        *,
        compress: str | None = None,
        options: Mapping[str, str] | None = None,
        band_metadata: Sequence[Mapping[str, Any]] | None = None,
        colormap: Sequence[tuple[int, int, int, int]] | None = None,
        gcps: Sequence[tuple[float, float, float, float, float]] | None = None,
        rpc: Sequence[float] | None = None,
        mask: bool = False,
    ) -> None: ...
    def _write_late_mask(self, mask: NDArray[Any]) -> None: ...
    def _finish_incomplete(self) -> None: ...

@final
class CogWriter:
    def __new__(
        cls,
        path: str,
        width: int,
        height: int,
        count: int,
        dtype: str,
        transform: Sequence[float],
        crs: str | None = None,
        nodata: float | None = None,
        metadata: Mapping[str, Any] | Sequence[tuple[Any, Any]] | None = None,
        *,
        compress: str | None = None,
        bigtiff: bool = False,
        options: Mapping[str, str] | None = None,
        band_metadata: Sequence[Mapping[str, Any]] | None = None,
        colormap: Sequence[tuple[int, int, int, int]] | None = None,
        gcps: Sequence[tuple[float, float, float, float, float]] | None = None,
        rpc: Sequence[float] | None = None,
        overview_resampling: str | None = None,
        mask: bool = False,
    ) -> CogWriter: ...
    @property
    def rows_written(self) -> int: ...
    def write(self, array: NDArray[Any], mask: NDArray[Any] | None = None) -> None: ...
    def close(self) -> None: ...
    def _discard(self) -> None: ...

@final
class ZarrWriter:
    def __new__(
        cls,
        path: str,
        width: int,
        height: int,
        count: int,
        dtype: str,
        transform: Sequence[float],
        crs: str | None = None,
        nodata: float | None = None,
        *,
        compress: str | None = None,
        options: Mapping[str, str] | None = None,
        band_metadata: Sequence[Mapping[str, Any]] | None = None,
    ) -> ZarrWriter: ...
    @staticmethod
    def open(path: str) -> ZarrWriter: ...
    @staticmethod
    def append(path: str, bands: int) -> ZarrWriter: ...
    @property
    def zarr_format(self) -> int: ...
    @property
    def dimension_names(self) -> list[str]: ...
    @property
    def attributes(self) -> str: ...
    @property
    def chunk_shape(self) -> tuple[int, int, int]: ...
    @property
    def block_shape(self) -> tuple[int, int, int]: ...
    def write_block(self, array: NDArray[Any], band: int, row: int, column: int) -> None: ...
    def finish(self) -> None: ...
    def stop(self) -> None: ...
    def remove(self) -> None: ...

@final
class Raster:
    """A raster dataset: a grid of pixels in one or more bands, with georeferencing."""

    @property
    def width(self) -> int: ...
    @property
    def height(self) -> int: ...
    @property
    def count(self) -> int: ...
    @property
    def shape(self) -> tuple[int, int, int]: ...
    @property
    def dtype(self) -> str: ...
    @property
    def data_type(self) -> str: ...
    def _repr_png_(self) -> bytes | None: ...
    @property
    def geolocation(self) -> list[tuple[str, str]] | None: ...
    @property
    def band_metadata(self) -> list[dict[str, Any]]: ...
    @property
    def band_descriptions(self) -> list[str | None]: ...
    def band_color_table(self, band: int = 1) -> list[tuple[int, int, int, int]] | None: ...
    def band_categories(self, band: int = 1) -> list[str]: ...
    def band_rat(self, band: int = 1) -> dict[str, Any] | None: ...
    @property
    def band_nodata(self) -> list[float | None]: ...
    @property
    def metadata_domains(self) -> list[tuple[int, str, list[tuple[str, str]]]]: ...
    @property
    def color_table(self) -> list[tuple[int, int, int, int]] | None: ...
    @property
    def metadata(self) -> list[tuple[str, str]]: ...
    @property
    def subdatasets(self) -> list[str]: ...
    @property
    def nodata(self) -> float | None: ...
    @property
    def crs(self) -> str | None: ...
    @property
    def crs_wkt(self) -> str | None: ...
    def assign_crs(self, crs: str | None = None) -> None: ...
    def assign_band_descriptions(self, descriptions: Sequence[str | None]) -> None: ...
    @property
    def transform(self) -> tuple[float, float, float, float, float, float]: ...
    @property
    def has_transform(self) -> bool: ...
    @property
    def gcps(self) -> list[tuple[float, float, float, float, float]]: ...
    @property
    def res(self) -> tuple[float, float]: ...
    @property
    def bounds(self) -> _Bounds: ...
    @property
    def driver(self) -> str: ...
    @property
    def overviews(self) -> list[tuple[int, int]]: ...
    @property
    def is_lazy(self) -> bool: ...
    @property
    def has_mask(self) -> bool: ...
    @property
    def block_size(self) -> tuple[int, int] | None: ...
    def _tiff_block_range(
        self, band: int, x: int, y: int, overview: int | None = None
    ) -> tuple[int, int] | None: ...
    def _prefetch_window(self, window: _Window, overview: int | None = None) -> None: ...
    def read(
        self,
        band: int | Sequence[int] | None = None,
        window: _Window | None = None,
        overview: int | None = None,
        *,
        out_dtype: DTypeLike | None = None,
    ) -> NDArray[Any]: ...
    def read_sampled(
        self,
        bands: Sequence[int],
        cols: Sequence[int],
        rows: Sequence[int],
        overview: int | None = None,
    ) -> NDArray[Any] | None: ...
    @staticmethod
    def _inherited_sample_bits(
        dtype: str,
        widths: list[str | None],
        nodata: list[float | None],
        compression: str | None,
        predictor: str,
        driver: str,
    ) -> int | None: ...
    def _sample_bits(self, overview: int | None = None) -> int | None: ...
    def _copy_sample_bits_for_output(
        self, overview: int | None, dtype: str, inherited: int
    ) -> int | None: ...
    def _tiff_overview_ifd(self, overview: int) -> tuple[bool, int] | None: ...
    def _overview_has_mask(self, overview: int) -> bool: ...
    def _overview_nodata(self, overview: int) -> list[float | None]: ...
    def _read_level_mask(
        self, window: _Window, overview: int | None = None
    ) -> NDArray[Any] | None: ...
    def read_mask(
        self, window: _Window | None = None, overview: int | None = None
    ) -> NDArray[Any] | None: ...
    def read_resampled(
        self,
        size: tuple[int, int],
        band: int | Sequence[int] | None = None,
        window: tuple[float, float, float, float] | None = None,
        resampling: str = "nearest",
        overview: int | str | None = None,
    ) -> NDArray[Any]: ...
    def read_resampled_masks(
        self,
        size: tuple[int, int],
        band: int | Sequence[int] | None = None,
        window: tuple[float, float, float, float] | None = None,
        resampling: str = "nearest",
        overview: int | str | None = None,
    ) -> NDArray[np.uint8]: ...
    def read_resampled_with_masks(
        self,
        size: tuple[int, int],
        band: int | Sequence[int] | None = None,
        window: tuple[float, float, float, float] | None = None,
        resampling: str = "nearest",
        overview: int | str | None = None,
    ) -> tuple[NDArray[Any], NDArray[np.uint8]]: ...
    @staticmethod
    def from_array(
        array: NDArray[Any],
        transform: Sequence[float],
        crs: str | None = None,
        nodata: float | None = None,
        metadata: Mapping[str, Any] | Sequence[tuple[Any, Any]] | None = None,
        *,
        complex_dtype: str | None = None,
        _keep_nodata: bool = False,
    ) -> Raster: ...
    @staticmethod
    def _from_pixels_of(
        path: str,
        transform: Sequence[float],
        crs: str | None,
        nodata: float | None,
        metadata: Mapping[str, Any] | Sequence[tuple[Any, Any]] | None,
    ) -> Raster: ...
    def write(
        self,
        path: str,
        driver: str | None = None,
        compress: str | None = None,
        tile_size: int | None = None,
        bigtiff: bool = False,
        options: Mapping[str, str] | None = None,
        *,
        band_metadata: Sequence[Mapping[str, Any]] | None = None,
        colormap: Sequence[tuple[int, int, int, int]] | None = None,
        overviews: Sequence[int] | Sequence[Raster | NDArray[Any]] | None = None,
        overview_resampling: str | None = None,
        gcps: Sequence[tuple[float, float, float, float, float]] | None = None,
        mask: NDArray[Any] | None = None,
        rpc: Sequence[float] | None = None,
        metadata: Mapping[str, Any] | Sequence[tuple[Any, Any]] | None = None,
    ) -> None: ...
    def to_bytes(
        self,
        filename: str = "raster.tif",
        driver: str | None = None,
        compress: str | None = None,
        tile_size: int | None = None,
    ) -> bytes: ...
    def __array__(
        self, dtype: DTypeLike | None = None, copy: bool | None = None
    ) -> NDArray[Any]: ...

@final
class Geometry:
    """A single vector geometry (OGC Simple Features and ISO SQL/MM circular-arc curve types)."""

    @staticmethod
    def from_gml(
        gml: str,
        *,
        swap_coordinates: Literal["auto", "yes", "no"] | str = "auto",
        invert_axis_order_if_lat_long: bool = True,
        accept_unclosed_ring: bool = True,
    ) -> Geometry: ...
    @staticmethod
    def from_geojson(geojson: str) -> Geometry: ...
    @staticmethod
    def from_wkb(
        data: bytes | bytearray | memoryview,
        *,
        warn_unclosed_ring: bool = True,
    ) -> Geometry: ...
    @staticmethod
    def from_ewkb(
        data: bytes | bytearray | memoryview,
        *,
        warn_unclosed_ring: bool = True,
    ) -> tuple[Geometry, int | None]: ...
    @staticmethod
    def from_wkt(wkt: str) -> Geometry: ...
    def to_gml(
        self,
        *,
        crs: str | None = None,
        srs_name_format: Literal["short", "ogc_urn", "ogc_url"] | str = "ogc_urn",
        gml_id: str | None = None,
        namespace_decl: bool = False,
        compound_curve: Literal["composite_curve", "curve"] | str = "composite_curve",
    ) -> str: ...
    def to_geojson(
        self,
        *,
        allow_curve: bool = False,
        rfc7946: bool = False,
        max_angle_step_deg: float | None = None,
    ) -> str: ...
    def to_jsonfg(self) -> str: ...
    def to_wkb(self) -> bytes: ...
    def to_ewkb(self, srid: int | None = None) -> bytes: ...
    def to_wkt(self) -> str: ...
    def to_linear(self, max_angle_step_deg: float | None = None) -> Geometry: ...
    def to_curve(self) -> Geometry: ...
    def to_multi(self) -> Geometry: ...
    def to_single(self) -> Geometry: ...
    def force_to(self, geometry_type: str) -> Geometry: ...
    def reproject(
        self,
        src_crs: str,
        dst_crs: str,
        *,
        s_coord_epoch: float | None = None,
        t_coord_epoch: float | None = None,
        allow_ballpark: bool | None = None,
        only_best: bool = False,
        promote_to_3d: bool = False,
    ) -> Geometry: ...
    @property
    def geometry_type(self) -> str: ...
    @property
    def is_curved(self) -> bool: ...
    @property
    def has_arcs(self) -> bool: ...
    @property
    def is_empty(self) -> bool: ...
    @property
    def has_z(self) -> bool: ...
    @property
    def has_m(self) -> bool: ...
    @property
    def bounds(self) -> _Bounds | None: ...

@final
class Layer:
    """A vector layer: features with geometries and attributes, in memory."""

    @property
    def name(self) -> str: ...
    @name.setter
    def name(self, name: str) -> None: ...
    @property
    def crs(self) -> str | None: ...
    @property
    def crs_wkt(self) -> str | None: ...
    @property
    def geometry_type(self) -> str: ...
    @property
    def fields(self) -> dict[str, str]: ...
    @property
    def list_types(self) -> dict[str, str]: ...
    @property
    def bounds(self) -> _Bounds | None: ...
    @property
    def __geo_interface__(self) -> dict[str, Any]: ...
    def __len__(self) -> int: ...
    def to_geojson(self) -> dict[str, Any]: ...
    def to_wkb(self) -> list[bytes | None]: ...
    def columns(self) -> dict[str, list[Any]]: ...
    def to_geopandas(self) -> Any: ...
    def to_crs(self, crs: str) -> Layer: ...
    def to_arrow(
        self,
        geometry_encoding: _GeometryEncoding = "wkb",
        coordinates: _CoordinateLayout = "separated",
        geometry_column: str = "geometry",
        fid_column: str | None = None,
    ) -> ArrowTable: ...
    def __arrow_c_stream__(self, requested_schema: object | None = None) -> object: ...
    @staticmethod
    def from_arrow(
        data: _ArrowData | _SupportsGeoInterface, name: str | None = None, crs: str | None = None
    ) -> Layer: ...
    @staticmethod
    def from_arrays(
        coords: ArrayLike,
        offsets: ArrayLike | tuple[ArrayLike, ...] | None = None,
        fields: dict[str, Any] | None = None,
        *,
        geometry_type: str = "Polygon",
        name: str = "layer",
        crs: str | None = None,
    ) -> Layer: ...
    @staticmethod
    def from_geojson(
        data: str | _GeoJSON,
        name: str | None = None,
        crs: str | None = None,
    ) -> Layer: ...
    def write(
        self,
        path: str,
        driver: str | None = None,
        *,
        kmz_resources: Mapping[str, bytes] | None = None,
        style_table: Sequence[tuple[str, str]] | None = None,
        preserve_declared_geometry_type: bool = False,
        preserve_fid: bool = False,
        cityjson_version: Literal["1.1", "2.0"] | None = None,
        citygml_version: Literal["2.0", "3.0"] | None = None,
        citygml_lod0_surface: Literal["footprint", "roof-edge"] | None = None,
        options: Mapping[str, str] | None = None,
    ) -> None: ...
    def to_bytes(
        self,
        filename: str = "layer.geojson",
        driver: str | None = None,
        *,
        kmz_resources: Mapping[str, bytes] | None = None,
        style_table: Sequence[tuple[str, str]] | None = None,
        preserve_declared_geometry_type: bool = False,
        preserve_fid: bool = False,
        cityjson_version: Literal["1.1", "2.0"] | None = None,
        citygml_version: Literal["2.0", "3.0"] | None = None,
        citygml_lod0_surface: Literal["footprint", "roof-edge"] | None = None,
        options: Mapping[str, str] | None = None,
    ) -> bytes: ...

@final
class VectorDataset:
    """A vector dataset: one or more layers."""

    @property
    def layers(self) -> list[Layer]: ...
    @property
    def layer_names(self) -> list[str]: ...
    @property
    def driver(self) -> str: ...
    @property
    def style_table(self) -> list[tuple[str, str]]: ...
    @property
    def list_types(self) -> dict[str, dict[str, str]]: ...
    def __len__(self) -> int: ...
    def __getitem__(self, key: int | str, /) -> Layer: ...
    def __iter__(self) -> Iterator[Layer]: ...
    def write(
        self,
        path: str,
        driver: str | None = None,
        *,
        kmz_resources: Mapping[str, bytes] | None = None,
        preserve_declared_geometry_type: bool = False,
        preserve_fid: bool = False,
        cityjson_version: Literal["1.1", "2.0"] | None = None,
        citygml_version: Literal["2.0", "3.0"] | None = None,
        citygml_lod0_surface: Literal["footprint", "roof-edge"] | None = None,
        options: Mapping[str, str] | None = None,
    ) -> None: ...

@final
class ArrowTable:
    """A layer as Arrow data, exported through the Arrow PyCapsule interface."""

    @property
    def num_rows(self) -> int: ...
    @property
    def num_columns(self) -> int: ...
    @property
    def column_names(self) -> list[str]: ...
    @property
    def num_batches(self) -> int: ...
    def __len__(self) -> int: ...
    def __arrow_c_stream__(self, requested_schema: object | None = None) -> object: ...
    def __arrow_c_schema__(self) -> object: ...
    def to_pyarrow(self) -> Any: ...

def from_arrow(
    data: _ArrowData | _SupportsGeoInterface, name: str | None = None, crs: str | None = None
) -> Layer: ...
@final
class ArrowArray:
    """An Arrow array, exported through the Arrow PyCapsule interface."""

    def __len__(self) -> int: ...
    def __arrow_c_array__(
        self, requested_schema: object | None = None
    ) -> tuple[object, object]: ...
    def __arrow_c_schema__(self) -> object: ...

@final
class PointCloud:
    """A point cloud in memory: columns of values, one per dimension."""

    @staticmethod
    def from_dict(arrays: dict[str, Any], crs: str | None = None) -> PointCloud: ...
    def __len__(self) -> int: ...
    def __contains__(self, name: str, /) -> bool: ...
    def __getitem__(self, name: str, /) -> NDArray[Any]: ...
    @property
    def dimensions(self) -> list[str]: ...
    @property
    def crs(self) -> str | None: ...
    @property
    def bounds(self) -> _Bounds3D | None: ...
    @property
    def header(self) -> dict[str, Any]: ...
    def to_dict(self) -> dict[str, NDArray[Any]]: ...
    def to_numpy(self) -> NDArray[np.void]: ...
    def filter(
        self,
        *,
        bounds: _Bounds | None = None,
        z_range: tuple[float, float] | None = None,
        classes: Sequence[int] | None = None,
        returns: Sequence[str] | None = None,
    ) -> PointCloud: ...
    def reproject(self, crs: str) -> PointCloud: ...
    def classification_counts(self) -> dict[int, int]: ...
    def write(
        self,
        path: str,
        *,
        format: str | None = None,
        point_format: int | None = None,
        minor_version: int | None = None,
        scale: _XYZ | None = None,
        offset: _XYZ | None = None,
        ply_encoding: str | None = None,
        ply_precision: int | None = None,
        dimensions: Sequence[str] | None = None,
        ept_data_type: str | None = None,
        ept_bounds: tuple[float, float, float, float, float, float] | None = None,
    ) -> None: ...
    def to_bytes(self, format: str = "LAZ", point_format: int | None = None) -> bytes: ...
    def range(self, limits: str) -> PointCloud: ...
    def sample(
        self,
        radius: float | None = None,
        *,
        cell: float | None = None,
        origin: _XYZ | None = None,
    ) -> PointCloud: ...
    def voxel_center_nearest_neighbor(self, cell: float = 1.0) -> PointCloud: ...
    def voxel_downsize(self, cell: float = 0.001, mode: str = "center") -> PointCloud: ...
    def outlier(
        self,
        method: str = "statistical",
        *,
        min_k: int = 2,
        radius: float = 1.0,
        mean_k: int = 8,
        multiplier: float = 2.0,
        classification: int = 7,
    ) -> PointCloud: ...
    def smrf(
        self,
        *,
        cell: float = 1.0,
        slope: float = 0.15,
        window: float | None = None,
        scalar: float = 1.25,
        threshold: float = 0.5,
        cut: float = 0.0,
        ignore: str | None = None,
        returns: Sequence[str] | None = None,
        ground_class: int = 2,
        other_class: int = 1,
        only_ground: bool = False,
    ) -> PointCloud: ...
    def pmf(
        self,
        *,
        cell_size: float = 1.0,
        exponential: bool = True,
        initial_distance: float = 0.15,
        max_distance: float = 2.5,
        max_window_size: float = 33.0,
        slope: float = 1.0,
        ignore: str | None = None,
        returns: Sequence[str] | None = None,
        ground_class: int = 2,
        other_class: int = 1,
        only_ground: bool = False,
    ) -> PointCloud: ...
    def csf(
        self,
        *,
        resolution: float = 1.0,
        rigidness: int = 3,
        step: float = 0.65,
        threshold: float = 0.5,
        hdiff: float = 0.3,
        iterations: int = 500,
        smooth: bool = True,
        ignore: str | None = None,
        returns: Sequence[str] | None = None,
        ground_class: int = 2,
        other_class: int = 1,
        only_ground: bool = False,
    ) -> PointCloud: ...
    def elm(
        self, *, cell: float = 10.0, threshold: float = 1.0, classification: int = 7
    ) -> PointCloud: ...
    def hag_nn(
        self,
        *,
        count: int = 1,
        max_distance: float = 0.0,
        allow_extrapolation: bool = True,
        ground_class: int = 2,
    ) -> PointCloud: ...
    def hag_delaunay(
        self, *, count: int = 10, allow_extrapolation: bool = True, ground_class: int = 2
    ) -> PointCloud: ...
    def crop(
        self,
        *,
        bounds: Sequence[str] | None = None,
        polygons: Sequence[str] | None = None,
        points: Sequence[Sequence[float]] | None = None,
        distance: float = 0.0,
        outside: bool = False,
        a_srs: str | None = None,
    ) -> PointCloud: ...
    def decimation(
        self, step: float = 1.0, *, offset: int = 0, limit: int | None = None
    ) -> PointCloud: ...
    def expression(self, expression: str) -> PointCloud: ...
    def assign(
        self,
        *,
        assignment: str | Sequence[str] | None = None,
        condition: str | None = None,
        value: str | Sequence[str] | None = None,
    ) -> PointCloud: ...
    def splitter(
        self,
        length: float = 1000.0,
        *,
        origin: tuple[float, float] | None = None,
        buffer: float = 0.0,
    ) -> list[PointCloud]: ...
    def chipper(self, capacity: int = 5000) -> list[PointCloud]: ...
    def normal(
        self, *, knn: int = 8, viewpoint: _XYZ | None = None, always_up: bool = True
    ) -> PointCloud: ...
    def cluster(
        self,
        tolerance: float = 1.0,
        *,
        min_points: int = 1,
        max_points: int | None = None,
        is3d: bool = True,
    ) -> PointCloud: ...
    def dbscan(
        self,
        eps: float = 1.0,
        *,
        min_points: int = 6,
        dimensions: Sequence[str] | None = None,
    ) -> PointCloud: ...
    def covariance_features(
        self,
        *,
        knn: int = 10,
        feature_set: str | Sequence[str] | None = None,
        mode: str = "sqrt",
        stride: int = 1,
        radius: float | None = None,
        min_k: int = 3,
        optimized: bool = False,
    ) -> PointCloud: ...
    def eigenvalues(
        self,
        *,
        knn: int = 8,
        normalize: bool = False,
        stride: int = 1,
        radius: float | None = None,
        min_k: int = 3,
    ) -> PointCloud: ...
    def approximate_coplanar(
        self, *, knn: int = 8, thresh1: float = 25.0, thresh2: float = 6.0
    ) -> PointCloud: ...
    def estimate_rank(self, *, knn: int = 8, thresh: float = 0.01) -> PointCloud: ...
    def lof(self, minpts: int = 10) -> PointCloud: ...
    def nndistance(self, k: int = 10, *, mode: str = "kth") -> PointCloud: ...
    def radial_density(self, radius: float = 1.0) -> PointCloud: ...
    def reciprocity(self, knn: int = 8) -> PointCloud: ...
    def miniball(self, knn: int = 8) -> PointCloud: ...
    def zsmooth(
        self, dim: str, *, radius: float = 1.0, medianpercent: float = 50.0
    ) -> PointCloud: ...
    def skewness_balancing(
        self, *, ground_class: int = 2, other_class: int = 1, only_ground: bool = False
    ) -> PointCloud: ...
    def head(self, count: int = 10, *, invert: bool = False) -> PointCloud: ...
    def tail(self, count: int = 10, *, invert: bool = False) -> PointCloud: ...
    def sort(self, dimensions: str | Sequence[str], *, order: str = "ASC") -> PointCloud: ...
    def locate(self, dimension: str, *, minmax: str = "max") -> PointCloud: ...
    def iqr(self, dimension: str, *, k: float = 1.5) -> PointCloud: ...
    def mad(
        self, dimension: str, *, k: float = 2.0, mad_multiplier: float = 1.4862
    ) -> PointCloud: ...
    def dem(self, raster: str | Raster, limits: str, *, band: int = 1) -> PointCloud: ...
    def colorization(
        self, raster: str | Raster, *, dimensions: str | Sequence[str] | None = None
    ) -> PointCloud: ...
    def overlay(
        self,
        datasource: _VectorSource,
        dimension: str,
        *,
        column: str | None = None,
        layer: str | None = None,
    ) -> PointCloud: ...
    def grid(
        self,
        resolution: float,
        *,
        method: str = "statistics",
        stat: str | Sequence[str] | None = None,
        dimension: str = "z",
        radius: float | None = None,
        power: float = 1.0,
        window_size: int = 0,
        bin_mode: bool = False,
        bounds: _Bounds | None = None,
        nodata: float = ...,  # -9999.0
        ot: str | None = None,
    ) -> Raster: ...
    def hexbin(
        self,
        edge_length: float | None = None,
        *,
        sample_size: int = 5000,
        threshold: int = 15,
        smooth: bool = True,
        preserve_topology: bool = True,
        hole_cull_area_tolerance: float | None = None,
        origin: tuple[float, float] | None = None,
        precision: int = 8,
    ) -> dict[str, Any]: ...
    def to_layer(
        self, dimensions: Sequence[str] | None = None, name: str | None = None
    ) -> Layer: ...

@final
class PointChunks:
    """The chunks of points of a `PointCloudFile`: an iterator of `PointCloud`."""

    def __iter__(self) -> PointChunks: ...
    def __next__(self) -> PointCloud: ...

@final
class PointCloudWriter:
    """Writes points as they come, in chunks, to a LAS, LAZ, COPC or PLY file."""

    def __new__(
        cls,
        path: str,
        template: PointCloud,
        *,
        format: str | None = None,
        point_format: int | None = None,
        minor_version: int | None = None,
        scale: _XYZ | None = None,
        offset: _XYZ | None = None,
    ) -> PointCloudWriter: ...
    def write(self, points: PointCloud) -> None: ...
    def close(self) -> None: ...
    def __enter__(self) -> PointCloudWriter: ...
    def __exit__(self, *args: object) -> bool: ...

@final
class PointCloudFile:
    """An open point cloud (LAS, LAZ, COPC, EPT, PLY or E57), its points read on demand."""

    @property
    def format(self) -> str: ...
    @property
    def ept_info(self) -> dict[str, Any] | None: ...
    @property
    def wave_packet_descriptors(self) -> list[dict[str, Any]]: ...
    def waveform(self, index: int, offset: int, size: int) -> NDArray[np.uint32]: ...
    def chunks(
        self,
        chunk_points: int = 0,
        *,
        bounds: _Bounds | None = None,
        z_range: tuple[float, float] | None = None,
        classes: Sequence[int] | None = None,
        returns: Sequence[str] | None = None,
        max_level: int | None = None,
        resolution: float | None = None,
        max_points: int | None = None,
    ) -> PointChunks: ...
    def template(self) -> PointCloud: ...
    @property
    def point_count(self) -> int: ...
    @property
    def crs(self) -> str | None: ...
    @property
    def bounds(self) -> _Bounds3D: ...
    @property
    def header(self) -> dict[str, Any]: ...
    @property
    def dimensions(self) -> dict[str, str]: ...
    def info(self, stats: bool = False) -> dict[str, Any]: ...
    def copc_nodes(self) -> list[dict[str, Any]]: ...
    def read(
        self,
        *,
        bounds: _Bounds | None = None,
        z_range: tuple[float, float] | None = None,
        classes: Sequence[int] | None = None,
        returns: Sequence[str] | None = None,
        max_level: int | None = None,
        resolution: float | None = None,
        max_points: int | None = None,
    ) -> PointCloud: ...

# Inputs taken by the operations. Raster paths are `str` only; vector paths may be `os.PathLike`.
_RasterSource: TypeAlias = str | Raster
_Layers: TypeAlias = Layer | VectorDataset | list[Layer] | tuple[Layer, ...]
_GeoJSON: TypeAlias = dict[str, Any] | _SupportsGeoInterface
# Geometries as data: GeoJSON (or WKT text, as `str`), a sequence of geometries or Features, or
# `(xmin, ymin, xmax, ymax)` bounds.
_Geometries: TypeAlias = _GeoJSON | Sequence[_GeoJSON] | tuple[float, float, float, float]
# A path to a vector dataset (a `str` that is GeoJSON or WKT is data), or vector data in memory.
_VectorSource: TypeAlias = str | os.PathLike[str] | _Layers | _Geometries | _ArrowData
# Vector data in memory; a `str` is GeoJSON text, not a path.
_VectorData: TypeAlias = _Layers | str | _Geometries | _ArrowData

# Opening and writing.

def open(path: str) -> Raster | VectorDataset: ...
def open_raster(path: str, lazy: bool = False) -> Raster: ...
def open_vrt(xml: str, sources: Mapping[str, bytes | str | os.PathLike[str]]) -> Raster: ...
def open_vector(
    path: str,
    layers: Sequence[str] | None = None,
    bbox: _Bounds | None = None,
    options: Mapping[str, str] | None = None,
) -> VectorDataset: ...
def pyogrio_read(
    path: str,
    skip_features: int = 0,
    max_features: int | None = None,
    read_geometry: bool = True,
    layer: str | None = None,
    encoding: str | None = None,
    where: str | None = None,
    summarize: bool = False,
    columns: Sequence[str] | None = None,
    bbox: tuple[float, float, float, float] | None = None,
) -> dict[str, Any]: ...
def open_bytes(
    data: bytes | bytearray, filename: str, lazy: bool = False
) -> Raster | VectorDataset: ...
def list_layers(path: str) -> list[str]: ...
def info(
    path: str,
    stats: bool = False,
    layers: Sequence[str] | None = None,
    hist: bool = False,
    options: Mapping[str, str] | None = None,
) -> dict[str, Any]: ...
def drivers() -> list[dict[str, Any]]: ...
def write_raster(
    raster: Raster,
    path: str,
    driver: str | None = None,
    compress: str | None = None,
    tile_size: int | None = None,
    bigtiff: bool = False,
    options: dict[str, str] | None = None,
) -> None: ...
def write_netcdf_groups(
    rasters: Sequence[tuple[str, Raster]] | Mapping[str, Raster],
    path: str,
    options: Mapping[str, str] | None = None,
) -> None: ...
def write_vector(
    data: _VectorData,
    path: str,
    driver: str | None = None,
    layer_name: str | None = None,
    crs: str | None = None,
    append: bool = False,
    overwrite: bool = False,
    *,
    preserve_declared_geometry_type: bool = False,
    preserve_fid: bool = False,
    cityjson_version: Literal["1.1", "2.0"] | None = None,
    citygml_version: Literal["2.0", "3.0"] | None = None,
    citygml_lod0_surface: Literal["footprint", "roof-edge"] | None = None,
    options: Mapping[str, str] | None = None,
) -> None: ...
@final
class FeatureStream:
    """A vector layer read as a stream of `Layer` chunks."""

    @property
    def name(self) -> str: ...
    @property
    def crs(self) -> str | None: ...
    @property
    def geometry_type(self) -> str: ...
    @property
    def fields(self) -> dict[str, str]: ...
    @property
    def batch_size(self) -> int: ...
    def __iter__(self) -> FeatureStream: ...
    def __next__(self) -> Layer: ...
    def read_all(self) -> Layer: ...
    def __arrow_c_stream__(self, requested_schema: object | None = None) -> object: ...

def open_stream(
    path: str,
    layer: str | None = None,
    *,
    batch_size: int = 65536,
    bbox: _Bounds | None = None,
    columns: Sequence[str] | None = None,
    options: Mapping[str, str] | None = None,
) -> FeatureStream: ...
def convert(
    src: str,
    dst: str,
    *,
    format: str | None = None,
    layers: Sequence[str] | None = None,
    t_srs: str | None = None,
    compress: str | None = None,
    tile_size: int | None = None,
    bigtiff: bool = False,
    srcwin: _Window | None = None,
    overview: int | None = None,
    where: str | None = None,
    spat: _Bounds | None = None,
    spat_srs: str | None = None,
    select: Sequence[str] | None = None,
    limit: int | None = None,
    sql: str | None = None,
    nln: str | None = None,
    nlt: str | None = None,
    explodecollections: bool = False,
    simplify: float | None = None,
    segmentize: float | None = None,
    s_srs: str | None = None,
    a_srs: str | None = None,
    append: bool = False,
    overwrite: bool = False,
    options: Mapping[str, str] | Sequence[tuple[str, str]] | None = None,
    overview_resampling: str | None = None,
    ct_opt: Mapping[str, str] | None = None,
    cityjson_version: Literal["1.1", "2.0"] | None = None,
    citygml_version: Literal["2.0", "3.0"] | None = None,
    citygml_lod0_surface: Literal["footprint", "roof-edge"] | None = None,
    preserve_fid: bool = False,
) -> None: ...

# Operations.

def render(
    src: _RasterSource | _VectorSource | os.PathLike[str],
    *,
    width: int | None = None,
    height: int | None = None,
    max_size: int = 1024,
    bands: Sequence[int] | None = None,
    colormap: str | None = None,
    stretch: str = "auto",
    layers: Sequence[str] | None = None,
    attribute: str | None = None,
) -> bytes:
    """Draws a raster or vector dataset as a PNG, reading as little of a raster as it can."""
    ...

def rasterize(
    src: _VectorSource,
    dst: str | None = None,
    *,
    layers: Sequence[str] | None = None,
    sql: str | None = None,
    burn: float | Sequence[float] | None = None,
    attribute: str | None = None,
    where: str | None = None,
    tr: tuple[float, float] | None = None,
    ts: tuple[int, int] | None = None,
    te: _Bounds | None = None,
    tap: bool = False,
    like: _RasterSource | None = None,
    background: _RasterSource | None = None,
    ot: str | None = None,
    init: float | Sequence[float] | None = None,
    nodata: float | None = None,
    all_touched: bool = False,
    add: bool = False,
    a_srs: str | None = None,
    format: str | None = None,
    compress: str | None = None,
    tile_size: int | None = None,
    bigtiff: bool = False,
    options: dict[str, str] | None = None,
) -> Raster: ...
def polygonize(
    src: _RasterSource,
    dst: str | None = None,
    *,
    band: int = 1,
    field: str = "DN",
    layer_name: str | None = None,
    connectedness: int = 4,
    nomask: bool = False,
    mask: _RasterSource | None = None,
    format: str | None = None,
    append: bool = False,
    overwrite: bool = False,
) -> Layer: ...
def transform_bounds(
    src_crs: str,
    dst_crs: str,
    bounds: tuple[float, float, float, float],
    densify_pts: int = 21,
) -> tuple[float, float, float, float]: ...
@overload
def transform_points(
    xs: Any,
    ys: Any,
    src_crs: str,
    dst_crs: str,
    zs: None = None,
    *,
    s_coord_epoch: float | None = None,
    t_coord_epoch: float | None = None,
    allow_ballpark: bool | None = None,
    only_best: bool = False,
    promote_to_3d: bool = False,
    errcheck: bool = True,
) -> tuple[NDArray[np.float64], NDArray[np.float64]]: ...
@overload
def transform_points(
    xs: Any,
    ys: Any,
    src_crs: str,
    dst_crs: str,
    zs: Any,
    *,
    s_coord_epoch: float | None = None,
    t_coord_epoch: float | None = None,
    allow_ballpark: bool | None = None,
    only_best: bool = False,
    promote_to_3d: bool = False,
    errcheck: bool = True,
) -> tuple[NDArray[np.float64], NDArray[np.float64], NDArray[np.float64]]: ...
def _geojson_crs_name(crs: str) -> str | None: ...
def config_push(options: dict[str, str | None]) -> None: ...
def config_pop() -> bool: ...
def usable_memory() -> int | None: ...
def _set_http_retry_logger(callback: object) -> None: ...
def _redact_diagnostic_location(location: str) -> str:
    """Remove authentication from a displayed URL without changing network input.

    Args:
        location: Location or diagnostic containing a URL.

    Returns:
        str: Diagnostic text without URL userinfo, queries or fragments.
    """
    ...

def _ensure_local_output(path: str) -> None: ...
def _set_warp_nodata_logger(callback: object) -> None: ...
def _polygons_to_cf(
    wkb: list[bytes],
) -> tuple[
    NDArray[np.float64],
    NDArray[np.float64],
    NDArray[np.int32],
    NDArray[np.int32],
    NDArray[np.int32],
]: ...
def _polygons_from_cf(
    x: NDArray[np.float64],
    y: NDArray[np.float64],
    node_count: NDArray[np.int32],
    part_node_count: NDArray[np.int32],
    interior_ring: NDArray[np.int32],
) -> list[bytes]: ...
def _panic_for_tests(message: str) -> None: ...
def config_get(key: str) -> str | None: ...
def sidecars_disabled() -> bool: ...
def set_path_specific_option(prefix: str, key: str, value: str | None = None) -> None: ...
def clear_path_specific_options(prefix: str | None = None) -> None: ...
def get_path_specific_option(path: str, key: str) -> str | None: ...
def set_allowed_drivers(
    drivers: Sequence[str] | None, kind: Literal["raster", "vector", "pointcloud"] | None = None
) -> None: ...
def allowed_drivers(
    kind: Literal["raster", "vector", "pointcloud"] | None = None,
) -> list[str] | None: ...
def check_drivers(path: str, drivers: Sequence[str]) -> None: ...
def canonical_driver_name(name: str) -> str: ...
def identify_drivers(path: str) -> tuple[list[str], str | None]: ...
def vector_byte_extension(data: bytes) -> str | None:
    """Suggest an extension using shared byte identifiers.

    Args:
        data: Bytes of a vector dataset.

    Returns:
        str | None: An extension, or None when a filename is needed.
    """
    ...

def network_stats() -> dict[str, Any]: ...
def reset_network_stats() -> None: ...
def clear_http_cache() -> None: ...
def block_cache_max() -> int: ...
def set_block_cache_max(nbytes: int) -> None: ...
def clear_block_cache() -> None: ...
def config_options() -> dict[str, str | None]: ...
def set_max_threads(threads: int) -> None: ...
def max_threads() -> int | None: ...
def _enter_thread_limit(threads: int) -> int: ...
def _exit_thread_limit(previous: int) -> None: ...
def _scoped_thread_limit() -> int | None: ...
def default_grid_search_paths() -> list[str]: ...
def set_grid_search_paths(paths: Sequence[str | os.PathLike[str]] | None) -> None: ...
def confine_grid_search_paths() -> None: ...
def register_grid(name: str, data: bytes) -> None: ...
def reset_grid_cache() -> None: ...
def set_network_enabled(enabled: bool | None) -> None: ...

class _CoordinateOperation(TypedDict):
    name: str
    accuracy: float | None
    grids: list[str]
    ballpark: bool

class _GridUse(TypedDict):
    name: str
    url: str | None
    direct_download: bool
    open_license: bool
    available: bool
    optional: bool

class _CrsEntry(TypedDict):
    authority: Literal["EPSG", "ESRI", "IAU_2015"]
    code: int
    name: str
    kind: Literal[
        "geographic_2d", "geographic_3d", "geocentric", "projected", "vertical", "compound", "other"
    ]
    deprecated: bool
    replaced_by: list[int]
    area_name: str | None
    bounds: list[float] | None
    projection_method: str | None
    celestial_body: str | None

def list_crs(
    text: str | None = None,
    *,
    authority: str | Sequence[str] | None = None,
    kind: str | Sequence[str] | None = None,
    include_deprecated: bool = False,
) -> list[_CrsEntry]: ...
def translate(
    src: _RasterSource,
    dst: str | None = None,
    *,
    bands: Sequence[int] | None = None,
    ot: str | None = None,
    srcwin: _Bounds | None = None,
    projwin: _Bounds | None = None,
    projwin_srs: str | None = None,
    outsize: tuple[int | str, int | str] | None = None,
    tr: tuple[float, float] | None = None,
    resampling: str | None = None,
    scale: bool | Sequence[float] | None = None,
    exponent: float | None = None,
    a_nodata: float | str | None = None,
    a_srs: str | None = None,
    a_ullr: _Bounds | None = None,
    overview: int | str | None = None,
    format: str | None = None,
    compress: str | None = None,
    tile_size: int | None = None,
    bigtiff: bool = False,
    options: dict[str, str] | None = None,
) -> Raster: ...
def warp(
    src: _RasterSource | Sequence[_RasterSource],
    dst: str | None = None,
    *,
    s_srs: str | None = None,
    t_srs: str | None = None,
    tr: tuple[float, float] | None = None,
    te: _Bounds | None = None,
    te_srs: str | None = None,
    ts: tuple[int, int] | None = None,
    dst_transform: tuple[float, float, float, float, float, float] | None = None,
    tap: bool = False,
    resampling: str = "near",
    overview: int | str | None = None,
    srcnodata: _Nodata | None = None,
    dstnodata: _Nodata | None = None,
    src_alpha: bool | int | str | None = None,
    dst_alpha: bool | int | str | None = None,
    ot: str | None = None,
    cutline: _VectorSource | None = None,
    cutline_all_touched: bool = False,
    crop_to_cutline: bool = False,
    et: float = 0.125,
    format: str | None = None,
    compress: str | None = None,
    tile_size: int | None = None,
    bigtiff: bool = False,
    options: dict[str, str] | None = None,
    gcps: Sequence[tuple[float, float, float, float, float]] | None = None,
    order: int = 0,
    gcp_method: str = "auto",
    rpc: Mapping[str, str] | None = None,
    to: Mapping[str, str] | None = None,
    wo: Mapping[str, str] | None = None,
    geoloc: bool = False,
    geolocation: Mapping[str, Any] | None = None,
    kernel_version: str | None = None,
    grid_invariant: bool | None = None,
    init: Raster | None = None,
    _sum_scale: float = 1.0,
    periodic_longitude: bool | None = None,
    copy_metadata: bool = True,
    progress: Callable[[float], object] | None = None,
) -> Raster: ...
def mosaic(
    srcs: _RasterSource | Sequence[_RasterSource],
    dst: str | None = None,
    *,
    resolution: str = "average",
    tr: tuple[float, float] | None = None,
    te: _Bounds | None = None,
    tap: bool = False,
    separate: bool = False,
    bands: Sequence[int] | None = None,
    nodata: _Nodata | None = None,
    srcnodata: _Nodata | None = None,
    dstnodata: _Nodata | None = None,
    resampling: str = "near",
    t_srs: str | None = None,
    format: str | None = None,
    compress: str | None = None,
    tile_size: int | None = None,
    bigtiff: bool = False,
    options: dict[str, str] | None = None,
) -> Raster | None: ...

# Terrain analysis and raster algebra.

def dem(
    src: _RasterSource,
    processing: str,
    dst: str | None = None,
    *,
    color_file: str | None = None,
    band: int = 1,
    z: float = 1.0,
    scale: float | None = None,
    xscale: float | None = None,
    yscale: float | None = None,
    azimuth: float | None = None,
    altitude: float | None = None,
    combined: bool = False,
    multidirectional: bool = False,
    igor: bool = False,
    alg: str | None = None,
    percent: bool = False,
    trigonometric: bool = False,
    zero_for_flat: bool = False,
    compute_edges: bool = False,
    alpha: bool = False,
    exact_color_entry: bool = False,
    nearest_color_entry: bool = False,
    format: str | None = None,
    compress: str | None = None,
    tile_size: int | None = None,
    bigtiff: bool = False,
    options: dict[str, str] | None = None,
    kernel_version: str = "3.12",
    max_memory_mib: float | None = None,
) -> Raster:
    """Compute terrain; GDAL 3.13 hillshade rounding varies across CPUs/architectures."""
    ...

def calc(
    calc: str | Sequence[str],
    dst: str | None = None,
    *,
    type: str | None = None,
    nodata: float | str | None = None,
    hide_nodata: bool = False,
    extent: str | None = None,
    projwin: _Bounds | None = None,
    all_bands: str | None = None,
    projection_check: bool = False,
    format: str | None = None,
    compress: str | None = None,
    tile_size: int | None = None,
    bigtiff: bool = False,
    options: dict[str, str] | None = None,
    **inputs: _RasterSource | int,
) -> Raster: ...
def vector_grid(
    src: _VectorSource,
    dst: str | None = None,
    *,
    algorithm: str = "invdist",
    zfield: str | None = None,
    zoffset: float = 0.0,
    zmultiply: float = 1.0,
    layers: Sequence[str] | None = None,
    sql: str | None = None,
    where: str | None = None,
    bbox: _Bounds | None = None,
    extent: _Bounds | None = None,
    size: tuple[int, int] | None = None,
    resolution: tuple[float, float] | None = None,
    ot: str | None = None,
    crs: str | None = None,
    power: float | None = None,
    smoothing: float | None = None,
    radius: float | None = None,
    radius1: float | None = None,
    radius2: float | None = None,
    angle: float | None = None,
    min_points: int | None = None,
    max_points: int | None = None,
    min_points_per_quadrant: int | None = None,
    max_points_per_quadrant: int | None = None,
    nodata: float | None = None,
    format: str | None = None,
    compress: str | None = None,
    tile_size: int | None = None,
    bigtiff: bool = False,
    options: dict[str, str] | None = None,
) -> Raster:
    """Grid scattered vector points into a raster, as gdal_grid."""
    ...

def lineref_create(
    lines: _VectorSource,
    points: _VectorSource,
    position_field: str,
    step: float,
    dst: str | None = None,
    *,
    lines_layer: str | None = None,
    points_layer: str | None = None,
    line_field: str | None = None,
    point_field: str | None = None,
    id_field: str = "uniq_uid",
    layer_name: str | None = None,
    format: str | None = None,
) -> Layer:
    """Cut a route into linear reference parts, as ogrlineref -create."""
    ...

def lineref_position(
    parts: _VectorSource, x: float, y: float, *, layer: str | None = None
) -> float:
    """The position of a point on linear reference parts, as ogrlineref -get_pos."""
    ...

def lineref_coordinates(
    parts: _VectorSource, position: float, *, layer: str | None = None
) -> list[tuple[float, float, float]]:
    """The coordinates of a position on linear reference parts, as ogrlineref -get_coord."""
    ...

def lineref_subline(
    parts: _VectorSource,
    begin: float,
    end: float,
    dst: str | None = None,
    *,
    layer: str | None = None,
    layer_name: str | None = None,
    format: str | None = None,
) -> Layer:
    """The route between two positions, as ogrlineref -get_subline."""
    ...

def viewshed(
    src: str | Raster,
    ox: float,
    oy: float,
    dst: str | None = None,
    *,
    oz: float = 2.0,
    tz: float = 0.0,
    md: float = 0.0,
    cc: float | None = None,
    om: str = "NORMAL",
    ov: int = 0,
    band: int = 1,
    os: int = 10,
    format: str | None = None,
    compress: str | None = None,
    tile_size: int | None = None,
    bigtiff: bool = False,
    options: dict[str, str] | None = None,
) -> Raster:
    """Single-observer or cumulative visibility, or minimum visible height on a projected DEM."""
    ...

def compare(
    reference: _RasterSource,
    input: _RasterSource,
    *,
    skip_all_optional: bool = False,
    skip_binary: bool = False,
    skip_crs: bool = False,
    skip_geotransform: bool = False,
    skip_overview: bool = False,
    skip_metadata: bool = False,
    skip_rpc: bool = False,
    skip_geolocation: bool = False,
    skip_subdataset: bool = False,
) -> dict[str, Any]:
    """Compare two rasters as ``gdal raster compare``: report, count and pixel statistics."""
    ...

def pixel_info(
    src: _RasterSource,
    positions: Sequence[tuple[float, float] | tuple[float, float, str]] | None = None,
    *,
    position_crs: str | None = None,
    position_dataset: _VectorSource | None = None,
    layer: str | None = None,
    include_fields: Sequence[str] | None = None,
    bands: Sequence[int] | None = None,
    overview: int | None = None,
    resampling: Literal["nearest", "bilinear", "cubic", "cubicspline"] = "nearest",
    promote_pixel_value_to_z: bool = False,
    format: Literal["geojson", "json", "csv", "text", "value"] = "geojson",
    field_sep: str = "\n",
    dst: str | None = None,
    output_format: str | None = None,
) -> Any:
    """Pixel values at positions, as ``gdal raster pixel-info`` and ``gdallocationinfo``."""
    ...

def xyz(
    src: _RasterSource,
    dst: str | os.PathLike[str] | None = None,
    *,
    bands: Sequence[int] | None = None,
    all_bands: bool = False,
    skip: int | tuple[int, int] | None = None,
    srcwin: _Window | None = None,
    skip_nodata: bool = False,
    src_nodata: float | Sequence[float] | None = None,
    dst_nodata: float | Sequence[float] | None = None,
    delimiter: str = " ",
) -> int | str:
    """Raster pixels as XYZ text, as ``gdal2xyz.py``: lines written to ``dst``, or the text."""
    ...

def _nearest_valid(
    valid: NDArray[np.bool_], x: NDArray[np.float64], y: NDArray[np.float64]
) -> NDArray[np.int64]: ...
def _interpolate_na(
    values: NDArray[np.float64],
    valid: NDArray[np.bool_],
    x: NDArray[np.float64],
    y: NDArray[np.float64],
    method: str,
    fill: float,
) -> NDArray[np.float64]: ...
def proximity(
    src: _RasterSource,
    dst: str | None = None,
    *,
    band: int = 1,
    values: Sequence[int] | str | None = None,
    distunits: str = "PIXEL",
    maxdist: float | None = None,
    nodata: float | None = None,
    use_input_nodata: bool = False,
    fixed_buf_val: float | None = None,
    ot: str = "Float32",
    format: str | None = None,
    compress: str | None = None,
    tile_size: int | None = None,
    bigtiff: bool = False,
    options: dict[str, str] | None = None,
) -> Raster: ...
def fill_nodata(
    src: _RasterSource | os.PathLike[str],
    dst: str | None = None,
    *,
    band: int = 1,
    mask: _RasterSource | os.PathLike[str] | None = None,
    max_distance: float = 100.0,
    interpolation: str = "inv_dist",
    smoothing_iterations: int = 0,
    format: str | None = None,
    compress: str | None = None,
    tile_size: int | None = None,
    bigtiff: bool = False,
    options: dict[str, str] | None = None,
) -> Raster: ...
def interpolate_na(
    src: _RasterSource | os.PathLike[str],
    dst: str | None = None,
    *,
    band: int = 1,
    mask: _RasterSource | os.PathLike[str] | None = None,
    method: str = "nearest",
    nan_missing: bool = False,
    format: str | None = None,
    compress: str | None = None,
    tile_size: int | None = None,
    bigtiff: bool = False,
    options: dict[str, str] | None = None,
) -> Raster: ...
def sieve(
    src: _RasterSource,
    dst: str | None = None,
    *,
    band: int = 1,
    threshold: int = 2,
    connectedness: int = 4,
    mask: _RasterSource | None = None,
    format: str | None = None,
    compress: str | None = None,
    tile_size: int | None = None,
    bigtiff: bool = False,
    options: dict[str, str] | None = None,
) -> Raster: ...
def unscale(
    src: _RasterSource,
    dst: str | None = None,
    *,
    ot: str | None = None,
    format: str | None = None,
    compress: str | None = None,
    tile_size: int | None = None,
    bigtiff: bool = False,
    options: dict[str, str] | None = None,
) -> Raster:
    """Applies band scales and offsets (GDAL's ``gdal raster unscale``)."""
    ...

def nodata_to_alpha(
    src: _RasterSource,
    dst: str | None = None,
    *,
    nodata: float | Sequence[float] | None = None,
    format: str | None = None,
    compress: str | None = None,
    tile_size: int | None = None,
    bigtiff: bool = False,
    options: dict[str, str] | None = None,
) -> Raster:
    """Replaces nodata values with an alpha band (GDAL's ``gdal raster nodata-to-alpha``)."""
    ...

def reclassify(
    src: _RasterSource,
    mapping: str,
    dst: str | None = None,
    *,
    ot: str | None = None,
    format: str | None = None,
    compress: str | None = None,
    tile_size: int | None = None,
    bigtiff: bool = False,
    options: dict[str, str] | None = None,
) -> Raster:
    """Maps values or ranges to new values (GDAL's ``gdal raster reclassify``)."""
    ...

def as_features(
    src: _RasterSource,
    dst: str | None = None,
    *,
    bands: Sequence[int] | None = None,
    geometry_type: Literal["none", "point", "polygon"] = "none",
    skip_nodata: bool = False,
    include_xy: bool = False,
    include_row_col: bool = False,
    layer_name: str = "pixels",
    format: str | None = None,
    append: bool = False,
    overwrite: bool = False,
) -> Layer:
    """One vector feature per pixel (GDAL's ``gdal raster as-features``)."""
    ...

def neighbors(
    src: _RasterSource,
    dst: str | None = None,
    *,
    kernel: str | Sequence[str],
    method: str | Sequence[str] | None = None,
    size: int | None = None,
    band: int | None = None,
    ot: str = "Float64",
    nodata: float | str | None = None,
    format: str | None = None,
    compress: str | None = None,
    tile_size: int | None = None,
    bigtiff: bool = False,
    options: dict[str, str] | None = None,
) -> Raster: ...
def nearblack(
    src: _RasterSource,
    dst: str | None = None,
    *,
    colors: str | Sequence[int] | Sequence[str | Sequence[int]] | None = None,
    white: bool = False,
    color_threshold: int = 15,
    pixel_distance: int = 2,
    add_alpha: bool = False,
    add_mask: bool = False,
    algorithm: str = "twopasses",
    format: str | None = None,
    compress: str | None = None,
    tile_size: int | None = None,
    bigtiff: bool = False,
    options: dict[str, str] | None = None,
) -> Raster: ...
def clean_collar(
    src: _RasterSource,
    dst: str | None = None,
    *,
    colors: str | Sequence[int] | Sequence[str | Sequence[int]] | None = None,
    white: bool = False,
    color_threshold: int = 15,
    pixel_distance: int = 2,
    add_alpha: bool = False,
    add_mask: bool = False,
    algorithm: str = "floodfill",
    format: str | None = None,
    compress: str | None = None,
    tile_size: int | None = None,
    bigtiff: bool = False,
    options: dict[str, str] | None = None,
) -> Raster: ...
def enhance(
    src: _RasterSource,
    dst: str | None = None,
    *,
    equalize: bool = False,
    config: str | None = None,
    src_scale: tuple[float, float] | None = None,
    lut_bins: int = 256,
    ot: str = "Byte",
    format: str | None = None,
    compress: str | None = None,
    tile_size: int | None = None,
    bigtiff: bool = False,
    options: dict[str, str] | None = None,
) -> Raster: ...
def enhance_luts(src: _RasterSource, *, config: str | None = None, lut_bins: int = 256) -> str: ...

# Point clouds.

def open_points(path: str) -> PointCloudFile: ...
def read_points(
    path: str,
    *,
    bounds: _Bounds | None = None,
    z_range: tuple[float, float] | None = None,
    classes: Sequence[int] | None = None,
    returns: Sequence[str] | None = None,
    max_level: int | None = None,
    resolution: float | None = None,
    max_points: int | None = None,
) -> PointCloud: ...
def read_points_bytes(data: bytes | bytearray) -> PointCloud: ...
def convert_points(
    src: str,
    dst: str,
    *,
    bounds: _Bounds | None = None,
    z_range: tuple[float, float] | None = None,
    classes: Sequence[int] | None = None,
    returns: Sequence[str] | None = None,
    max_level: int | None = None,
    resolution: float | None = None,
    max_points: int | None = None,
    a_srs: str | None = None,
    t_srs: str | None = None,
    point_format: int | None = None,
    minor_version: int | None = None,
    scale: _XYZ | None = None,
    offset: _XYZ | None = None,
    dimensions: Sequence[str] | None = None,
    chunk_points: int = 0,
    ply_encoding: str | None = None,
    ply_precision: int | None = None,
    ept_data_type: str | None = None,
    ept_bounds: tuple[float, float, float, float, float, float] | None = None,
    append: bool = False,
) -> None: ...
def merge_points(clouds: Sequence[PointCloud]) -> PointCloud: ...
def build_vpc(inputs: Sequence[str], dst: str) -> int: ...
def append_points(
    dataset: str,
    inputs: Sequence[str],
    *,
    bounds: _Bounds | None = None,
    z_range: tuple[float, float] | None = None,
    classes: Sequence[int] | None = None,
    returns: Sequence[str] | None = None,
    a_srs: str | None = None,
    t_srs: str | None = None,
    chunk_points: int = 0,
    leaf_points: int | None = None,
    memory_points: int | None = None,
) -> None: ...
def grid_points(
    path: str,
    resolution: float,
    *,
    method: str = "statistics",
    stat: str | Sequence[str] | None = None,
    dimension: str = "z",
    radius: float | None = None,
    power: float = 1.0,
    window_size: int = 0,
    bin_mode: bool = False,
    bounds: _Bounds | None = None,
    nodata: float = ...,  # -9999.0
    ot: str | None = None,
    classes: Sequence[int] | None = None,
    returns: Sequence[str] | None = None,
    a_srs: str | None = None,
) -> Raster: ...

# Helpers of terrio.rio.

def tiff_tags(path: str) -> list[dict[int, str | bytes | list[int] | list[float]]] | None: ...
def tiff_infers_cog_layout(path: str) -> bool: ...
def gdal_compat() -> str: ...
def resampled_region(
    resampling: str,
    raster_size: tuple[int, int],
    window: tuple[int, int, int, int],
    fwindow: tuple[float, float, float, float],
    buf: tuple[int, int],
    block_width: int,
    dataset: bool = False,
) -> tuple[int, int, int, int]: ...
def resampled_read(
    data: Any,
    region: tuple[int, int, int, int],
    resampling: str,
    raster_size: tuple[int, int],
    window: tuple[int, int, int, int],
    fwindow: tuple[float, float, float, float],
    buf: tuple[int, int],
    block_width: int,
    nodata: float | None = None,
    masks: Any = None,
    dataset: bool = False,
) -> Any: ...
def crs_info(crs: str) -> dict[str, Any]: ...
def proj_boolean_parameters(definition: str) -> list[tuple[str, bool]]:
    """Normalize recognized flags with the shared CRS parser.

    Args:
        definition: A PROJ parameter string.

    Returns:
        list: Parameter names and boolean values, in definition order.
    """
    ...

def crs_to_projjson(crs: str) -> str: ...
def crs_to_proj4(crs: str) -> str | None: ...
def crs_to_proj4_gdal(crs: str) -> str | None: ...
def crs_to_wkt1_strict(crs: str) -> str | None: ...
def crs_equals(a: str, b: str, ignore_axis_order: bool = False) -> bool: ...
def crs_projjson(crs: str, database: bool) -> str: ...
def gcp_transform(
    gcps: Sequence[tuple[float, float, float, float, float]],
    xs: Sequence[float],
    ys: Sequence[float],
    inverse: bool = False,
    method: str = "polynomial",
    order: int = 0,
) -> tuple[list[float], list[float]]: ...
def write_copy_vrt(dst_path: str, spec: Mapping[str, Any]) -> None: ...
def suggested_grid(
    width: int,
    height: int,
    transform: Sequence[float],
    src_crs: str,
    dst_crs: str,
    gcps: Sequence[tuple[float, float, float, float, float]] | None = None,
    order: int = 0,
    gcp_method: str = "auto",
    rpc: Mapping[str, str] | None = None,
    rpc_options: Mapping[str, str] | None = None,
    transform_options: Mapping[str, str] | None = None,
) -> tuple[tuple[float, float, float, float, float, float], int, int]: ...
def warped_vrt_type(
    src_type: str,
    src_nodata: Sequence[float | None],
    dst_nodata: Sequence[float | None],
    kernel_version: str | None = None,
) -> tuple[str, list[float | None]]: ...
def _check_sum_window(pixels: int, pixel_bytes: int) -> None: ...
def _window_converts(src: str, work: str) -> bool: ...
@final
class CancelToken:
    def __new__(cls) -> CancelToken: ...
    def cancel(self) -> None: ...
    @property
    def cancelled(self) -> bool: ...

@final
class _CancelScope:
    def __new__(
        cls,
        token: CancelToken,
        timeout_secs: float | None = None,
        deadline: float | None = None,
        parent: _CancelScope | None = None,
    ) -> _CancelScope: ...
    def is_cancelled(self) -> bool: ...

@final
class RegionWarp:
    def __new__(
        cls,
        src_size: tuple[int, int],
        src_transform: Sequence[float],
        src_crs: str,
        dst_crs: str,
        dst_transform: Sequence[float],
        resampling: str,
        error_threshold: float,
        dtype: str,
        src_nodata: Sequence[float | None],
        dst_nodata: float | None = None,
        gcps: Sequence[tuple[float, float, float, float, float]] | None = None,
        gcp_order: int = 0,
        gcp_method: str = "auto",
        rpc: Mapping[str, str] | None = None,
        rpc_options: Mapping[str, str] | None = None,
        kernel_version: str | None = None,
        sum_scale: float = 1.0,
        grid_invariant: bool | None = None,
        periodic_longitude: bool | None = None,
        source_extra: int | None = None,
        sample_steps_all: bool = False,
        resolve_working_type: bool = False,
        transform_options: Mapping[str, str] | None = None,
    ) -> RegionWarp: ...
    def source_window(self, region: _Window) -> _Window | None: ...
    def warp(
        self,
        region: _Window,
        window: _Window,
        data: NDArray[Any],
        mask: NDArray[Any] | None = None,
        init: float = 0.0,
        padded_scale: bool = False,
        src_nodata: Sequence[float | None] | None = None,
        *,
        progress: Callable[[float], object] | None = None,
    ) -> tuple[NDArray[Any], NDArray[np.bool_]]: ...
    def _warp_from(
        self,
        raster: Raster,
        level: int | None,
        region: _Window,
        window: _Window,
        bands: Sequence[int],
        init: float = 0.0,
        padded_scale: bool = False,
        dtype: str | None = None,
        alpha: int | None = None,
        dataset_mask: bool = False,
        src_nodata: Sequence[float | None] | None = None,
        *,
        progress: Callable[[float], object] | None = None,
    ) -> tuple[NDArray[Any], NDArray[np.bool_]]: ...

@final
class RpcTransformer:
    def __new__(
        cls, rpc: Mapping[str, str], options: Mapping[str, str] | None = None
    ) -> RpcTransformer: ...
    def transform(
        self,
        xs: Sequence[float],
        ys: Sequence[float],
        zs: Sequence[float],
        to_pixel: bool = False,
    ) -> tuple[list[float], list[float], list[bool]]: ...

def cli_main(args: Sequence[str], terrio: Sequence[str] | None = None) -> int: ...
@final
class MultidimDataset:
    @property
    def array_paths(self) -> list[str]: ...
    @property
    def group_paths(self) -> list[str]: ...
    def check(self) -> dict[str, int]: ...
    def info(self) -> dict[str, Any]: ...
    def array(self, name: str) -> MultidimArray: ...
    def __getitem__(self, key: str, /) -> MultidimArray: ...
    def read_strings(self, name: str) -> list[str]: ...
    def read_string(self, name: str) -> str: ...
    def write(self, destination: str | os.PathLike[str]) -> None: ...
    def to_bytes(self) -> bytes: ...
    def to_zarr_store(self) -> dict[str, bytes]: ...

@final
class MultidimArray:
    @property
    def path(self) -> str: ...
    @property
    def shape(self) -> tuple[int, ...]: ...
    @property
    def dimension_names(self) -> list[str]: ...
    @property
    def dtype(self) -> str: ...
    @property
    def attributes(self) -> dict[str, Any]: ...
    @property
    def coordinates(self) -> list[str]: ...
    def info(self) -> dict[str, Any]: ...
    def isel(self, dimension: str, index: int) -> MultidimArray: ...
    def isel_axis(self, axis: int, index: int) -> MultidimArray: ...
    def slice_axis(self, axis: int, start: int, count: int, step: int = 1) -> MultidimArray: ...
    def slice(self, dimension: str, start: int, count: int, step: int = 1) -> MultidimArray: ...
    def transpose(self, dimensions: list[str] | None = None) -> MultidimArray: ...
    def read(self) -> NDArray[Any]: ...

def open_multidim(src: str | os.PathLike[str] | bytes | dict[str, bytes]) -> MultidimDataset: ...
def open_catalog(
    index: _VectorSource | str,
    sources: Mapping[str, _RasterSource] | None = None,
    *,
    layer: str | None = None,
    location_field: str | None = None,
    sort_field: str | None = None,
    sort_descending: bool | None = None,
    tr: tuple[float, float] | None = None,
    te: tuple[float, float, float, float] | None = None,
    srs: str | None = None,
    bands: int | None = None,
    ot: str | None = None,
    nodata: float | None = None,
    alpha_band: int | None = None,
    cache_size: int | None = None,
    resampling: str | None = None,
) -> Raster: ...
def pansharpen(
    pan: str | Raster,
    spectral: str | Raster | Sequence[str | Raster],
    dst: str | None = None,
    *,
    weights: Sequence[float] | None = None,
    bands: Sequence[int] | None = None,
    pan_band: int = 1,
    resampling: str = "cubic",
    bitdepth: int | None = None,
    nodata: float | str | None = None,
    spat_adjust: str = "union",
    ot: str | None = None,
    format: str | None = None,
    compress: str | None = None,
    tile_size: int | None = None,
    bigtiff: bool = False,
    options: dict[str, str] | None = None,
) -> Raster:
    """Weighted Brovey pansharpening; persistent inputs and a .vrt destination create a lazy VRT."""
    ...

def sql(src: Any, query: str, *, layers: list[str] | None = None, nlt: str | None = None) -> Layer:
    """Run the documented SQL subset with grouped summaries and spatial functions.

    As in GDAL's OGR SQL, the result keeps the geometry without the query naming it;
    DISTINCT, GROUP BY and summaries discard it. ``nlt`` converts the result's geometries
    as ``ogr2ogr -sql ... -nlt`` does: ``"NONE"`` drops them, and a single-layer query of a
    GeoParquet path then leaves its geometry column unread unless it uses it (joins and WHERE
    clauses with spatial functions read the layer whole).
    """
    ...

def simplify(
    src: Any,
    tolerance: float,
    *,
    layer: str | None = None,
    method: str = "preserve-topology",
    collapse: str = "keep",
) -> Layer:
    """Topology-preserving (JTS) or Douglas-Peucker simplification; Z kept, M dropped."""
    ...

@overload
def simplify_wkb(
    geometries: Any,
    tolerance: float,
    *,
    collapse: str = "keep",
    stats: Literal[False] = False,
) -> Any: ...
@overload
def simplify_wkb(
    geometries: Any,
    tolerance: float,
    *,
    collapse: str = "keep",
    stats: Literal[True],
) -> tuple[Any, dict[str, int | float]]: ...
@overload
def gml_to_wkb(  # type: ignore[overload-overlap]
    gml: str,
    *,
    swap_coordinates: Literal["auto", "yes", "no"] | str = "auto",
    invert_axis_order_if_lat_long: bool = True,
    accept_unclosed_ring: bool = True,
    srid: int | None = None,
) -> bytes: ...
@overload
def gml_to_wkb(
    gml: Iterable[str | None],
    *,
    swap_coordinates: Literal["auto", "yes", "no"] | str = "auto",
    invert_axis_order_if_lat_long: bool = True,
    accept_unclosed_ring: bool = True,
    srid: int | None = None,
) -> list[bytes | None]: ...
@overload
def wkb_to_gml(
    wkb: bytes | bytearray | memoryview,
    *,
    crs: str | None = None,
    srs_name_format: Literal["short", "ogc_urn", "ogc_url"] | str = "ogc_urn",
    gml_id: str | None = None,
    namespace_decl: bool = False,
    compound_curve: Literal["composite_curve", "curve"] | str = "composite_curve",
    warn_unclosed_ring: bool = True,
) -> str: ...
@overload
def wkb_to_gml(
    wkb: Any,
    *,
    crs: str | None = None,
    srs_name_format: Literal["short", "ogc_urn", "ogc_url"] | str = "ogc_urn",
    gml_id: str | None = None,
    namespace_decl: bool = False,
    compound_curve: Literal["composite_curve", "curve"] | str = "composite_curve",
    warn_unclosed_ring: bool = True,
) -> list[str | None]: ...
@overload
def geojson_to_wkb(geojson: str, *, srid: int | None = None) -> bytes: ...  # type: ignore[overload-overlap]
@overload
def geojson_to_wkb(
    geojson: Iterable[str | None], *, srid: int | None = None
) -> list[bytes | None]: ...
@overload
def wkb_to_geojson(
    wkb: bytes | bytearray | memoryview,
    *,
    allow_curve: bool = False,
    rfc7946: bool = False,
    max_angle_step_deg: float | None = None,
    warn_unclosed_ring: bool = True,
) -> str: ...
@overload
def wkb_to_geojson(
    wkb: Any,
    *,
    allow_curve: bool = False,
    rfc7946: bool = False,
    max_angle_step_deg: float | None = None,
    warn_unclosed_ring: bool = True,
) -> list[str | None]: ...
@final
class Transformer:
    def __new__(
        cls,
        src_crs: str,
        dst_crs: str,
        *,
        s_coord_epoch: float | None = None,
        t_coord_epoch: float | None = None,
        allow_ballpark: bool | None = None,
        only_best: bool = False,
        promote_to_3d: bool = False,
    ) -> Transformer: ...
    @property
    def src_crs(self) -> str: ...
    @property
    def dst_crs(self) -> str: ...
    @property
    def is_identity(self) -> bool: ...
    def inverse(self) -> Transformer: ...
    def operation_at(self, x: float, y: float, z: float = 0.0) -> _CoordinateOperation | None:
        """Inspect the coordinate operation transform_3d uses at (x, y, z)."""
        ...
    def best_operation_grids_at(self, x: float, y: float, z: float = 0.0) -> list[_GridUse]:
        """List required horizontal/compound grids at (x, y, z), downloaded or missing."""
        ...
    def best_operation_grids_3d_at(self, x: float, y: float, z: float = 0.0) -> list[_GridUse]:
        """List required 3D grids; query without allow_ballpark=False when grids are missing."""
        ...
    def transform_geometry(self, geometry: Geometry) -> Geometry: ...
    @overload
    def transform_wkb(
        self,
        wkb: bytes | bytearray | memoryview,
        *,
        srid: int | None = None,
        warn_unclosed_ring: bool = True,
    ) -> bytes: ...
    @overload
    def transform_wkb(
        self, wkb: Any, *, srid: int | None = None, warn_unclosed_ring: bool = True
    ) -> Any: ...

@overload
def reproject_wkb(
    wkb: bytes | bytearray | memoryview,
    src_crs: str,
    dst_crs: str,
    *,
    s_coord_epoch: float | None = None,
    t_coord_epoch: float | None = None,
    allow_ballpark: bool | None = None,
    only_best: bool = False,
    promote_to_3d: bool = False,
    srid: int | None = None,
    warn_unclosed_ring: bool = True,
) -> bytes: ...
@overload
def reproject_wkb(
    wkb: Any,
    src_crs: str,
    dst_crs: str,
    *,
    s_coord_epoch: float | None = None,
    t_coord_epoch: float | None = None,
    allow_ballpark: bool | None = None,
    only_best: bool = False,
    promote_to_3d: bool = False,
    srid: int | None = None,
    warn_unclosed_ring: bool = True,
) -> Any: ...
@overload
def to_linear_wkb(
    wkb: bytes | bytearray | memoryview,
    max_angle_step_deg: float | None = None,
    *,
    srid: int | None = None,
    warn_unclosed_ring: bool = True,
) -> bytes: ...
@overload
def to_linear_wkb(
    wkb: Any,
    max_angle_step_deg: float | None = None,
    *,
    srid: int | None = None,
    warn_unclosed_ring: bool = True,
) -> Any: ...
@overload
def to_curve_wkb(
    wkb: bytes | bytearray | memoryview,
    *,
    srid: int | None = None,
    warn_unclosed_ring: bool = True,
) -> bytes: ...
@overload
def to_curve_wkb(
    wkb: Any,
    *,
    srid: int | None = None,
    warn_unclosed_ring: bool = True,
) -> Any: ...
@overload
def is_curved_wkb(
    wkb: bytes | bytearray | memoryview,
    *,
    arcs_only: bool = False,
    warn_unclosed_ring: bool = True,
) -> bool: ...
@overload
def is_curved_wkb(
    wkb: Any,
    *,
    arcs_only: bool = False,
    warn_unclosed_ring: bool = True,
) -> list[bool | None]: ...
@overload
def wkb_bounds(
    wkb: bytes | bytearray | memoryview,
    *,
    warn_unclosed_ring: bool = True,
) -> _Bounds | None: ...
@overload
def wkb_bounds(wkb: Any, *, warn_unclosed_ring: bool = True) -> list[_Bounds | None]: ...
@overload
def to_multi_wkb(
    wkb: bytes | bytearray | memoryview,
    *,
    srid: int | None = None,
    warn_unclosed_ring: bool = True,
) -> bytes: ...
@overload
def to_multi_wkb(
    wkb: Any,
    *,
    srid: int | None = None,
    warn_unclosed_ring: bool = True,
) -> Any: ...
@overload
def to_single_wkb(
    wkb: bytes | bytearray | memoryview,
    *,
    srid: int | None = None,
    warn_unclosed_ring: bool = True,
) -> bytes: ...
@overload
def to_single_wkb(
    wkb: Any,
    *,
    srid: int | None = None,
    warn_unclosed_ring: bool = True,
) -> Any: ...
@overload
def force_to_wkb(
    wkb: bytes | bytearray | memoryview,
    geometry_type: str,
    *,
    srid: int | None = None,
    warn_unclosed_ring: bool = True,
) -> bytes: ...
@overload
def force_to_wkb(
    wkb: Any,
    geometry_type: str,
    *,
    srid: int | None = None,
    warn_unclosed_ring: bool = True,
) -> Any: ...
@overload
def wkb_to_ewkb(
    wkb: bytes | bytearray | memoryview,
    srid: int | None = None,
    *,
    warn_unclosed_ring: bool = True,
) -> bytes: ...
@overload
def wkb_to_ewkb(
    wkb: Any,
    srid: int | None = None,
    *,
    warn_unclosed_ring: bool = True,
) -> Any: ...
def segmentize(src: Any, max_length: float, *, layer: str | None = None) -> Layer:
    """Add vertices so that no segment is longer than ``max_length`` (OGR segmentize)."""
    ...

def convex_hull(src: Any, *, layer: str | None = None) -> Layer:
    """The convex hull of each geometry."""
    ...

def concave_hull(
    src: Any,
    ratio: float,
    *,
    allow_holes: bool = False,
    tight: bool = False,
    layer: str | None = None,
) -> Layer:
    """The concave hull of each geometry, of its polygons for polygonal input."""
    ...

def swap_xy(src: Any, *, layer: str | None = None) -> Layer:
    """Swap the X and Y coordinates of every geometry."""
    ...

def set_geom_type(
    src: Any,
    *,
    geometry_type: str | None = None,
    multi: bool = False,
    single: bool = False,
    linear: bool = False,
    curve: bool = False,
    dim: str | None = None,
    layer_only: bool = False,
    feature_only: bool = False,
    skip: bool = False,
    layer: str | None = None,
) -> Layer:
    """Change geometry types and dimensions, as gdal vector set-geom-type."""
    ...

def combine(
    src: Any,
    *,
    group_by: Sequence[str] | None = None,
    keep_nested: bool = False,
    add_extra_fields: str = "no",
    layer: str | None = None,
) -> Layer:
    """Combine geometries into collections, one feature per group of field values."""
    ...

def sort(src: Any, *, method: str = "hilbert", layer: str | None = None) -> Layer:
    """Sort features spatially (``"hilbert"`` or ``"strtree"``); null geometries last."""
    ...

class _VsiEntry(TypedDict):
    name: str
    type: Literal["file", "directory"]
    size: int | None
    modified: int | None
    last_modification_date: str | None
    permissions: str | None
    etag: str | None

class _VsiReport(TypedDict):
    copied: int
    bytes: int
    unchanged: int
    deleted: int
    errors: list[tuple[str, str]]

def vsi_list(
    path: str,
    *,
    recursive: bool = False,
    depth: int | None = None,
    absolute: bool = False,
    long: bool = False,
) -> list[_VsiEntry]:
    """List a directory (local, /vsimem/, cloud, HTTP index, zip or tar), like `gdal vsi list`."""
    ...

def vsi_stat(path: str) -> _VsiEntry | None:
    """Describe one location, or None when nothing is there."""
    ...

def vsi_copy(
    src: str, dst: str, *, recursive: bool = False, skip_errors: bool = False
) -> _VsiReport:
    """Copy a file or directory between locations, like `gdal vsi copy`."""
    ...

def vsi_delete(path: str, *, recursive: bool = False) -> _VsiReport:
    """Delete a file or directory, refusing dangerous targets, like `gdal vsi delete`."""
    ...

def vsi_move(src: str, dst: str) -> _VsiReport:
    """Move or rename a file or directory, like `gdal vsi move`."""
    ...

def vsi_sync(
    src: str, dst: str, *, recursive: bool = False, strategy: str = "timestamp"
) -> _VsiReport:
    """Copy the files missing or out of date in the target, like `gdal vsi sync`."""
    ...

def vsi_read(path: str) -> bytes:
    """Read a whole file of any location."""
    ...

def vsi_write(path: str, data: bytes) -> None:
    """Write a file (local, /vsimem/, S3 or Azure), replacing it."""
    ...

@overload
def concat(
    srcs: Sequence[Any],
    dst: str | None = None,
    *,
    layers: list[str] | None = None,
    mode: Literal["merge-per-layer-name", "stack", "single"] = "merge-per-layer-name",
    output_layer: str | None = None,
    source_layer_field_name: str | None = None,
    source_layer_field_content: str | None = None,
    field_strategy: Literal["union", "intersection"] = "union",
    src_crs: str | None = None,
    dst_crs: str | None = None,
    format: str | None = None,
    load: Literal[True] = True,
) -> VectorDataset: ...
@overload
def concat(
    srcs: Sequence[Any],
    dst: str,
    *,
    layers: list[str] | None = None,
    mode: Literal["merge-per-layer-name", "stack", "single"] = "merge-per-layer-name",
    output_layer: str | None = None,
    source_layer_field_name: str | None = None,
    source_layer_field_content: str | None = None,
    field_strategy: Literal["union", "intersection"] = "union",
    src_crs: str | None = None,
    dst_crs: str | None = None,
    format: str | None = None,
    load: Literal[False],
) -> None: ...
@overload
def concat(
    srcs: Sequence[Any],
    dst: str,
    *,
    layers: list[str] | None = None,
    mode: Literal["merge-per-layer-name", "stack", "single"] = "merge-per-layer-name",
    output_layer: str | None = None,
    source_layer_field_name: str | None = None,
    source_layer_field_content: str | None = None,
    field_strategy: Literal["union", "intersection"] = "union",
    src_crs: str | None = None,
    dst_crs: str | None = None,
    format: str | None = None,
    load: bool,
) -> VectorDataset | None: ...
def partition(
    src: Any,
    dst: str,
    fields: list[str] | None = None,
    *,
    layers: list[str] | None = None,
    scheme: Literal["hive", "flat"] = "hive",
    pattern: str | None = None,
    feature_limit: int | None = None,
    max_file_size: int | None = None,
    omit_partitioned_fields: bool = False,
    format: str | None = None,
    overwrite: bool = False,
    append: bool = False,
) -> list[str]:
    """Partition a vector dataset into files by field values (gdal vector partition)."""
    ...

def set_field_type(
    src: Any,
    field_type: str,
    *,
    field_name: str | None = None,
    src_field_type: str | None = None,
    layers: list[str] | None = None,
    active_layer: str | None = None,
) -> VectorDataset:
    """Change field types with GDAL's value conversions (gdal vector set-field-type)."""
    ...

def make_point(
    src: Any,
    x: str,
    y: str,
    *,
    z: str | None = None,
    m: str | None = None,
    crs: str | None = None,
    layer: str | None = None,
) -> Layer:
    """Point geometries from coordinate fields (gdal vector make-point)."""
    ...

def export_schema(src: Any, *, layers: list[str] | None = None) -> dict[str, Any]:
    """The OGR_SCHEMA document of a vector dataset (gdal vector export-schema)."""
    ...

def create_vector(
    dst: str,
    *,
    schema: Mapping[str, Any] | str | os.PathLike[str] | None = None,
    like: Any = None,
    layers: list[str] | None = None,
    output_layer: str | None = None,
    geometry_type: str | None = None,
    crs: str | None = None,
    fid: str | None = None,
    fields: list[str] | None = None,
    format: str | None = None,
    update: bool = False,
    overwrite: bool = False,
) -> None:
    """Create a vector dataset of empty layers (gdal vector create)."""
    ...

def rename_layer(
    src: Any,
    dst: str | None = None,
    *,
    in_place: bool = False,
    input_layer: str | None = None,
    output_layer: str | None = None,
    ascii: bool = False,
    lower_case: bool = False,
    filename_compatible: bool = False,
    reserved_characters: str | None = None,
    replacement_character: str | None = None,
    max_length: int | None = None,
    format: str | None = None,
) -> VectorDataset: ...
def edit_vector(
    src: Any,
    dst: str | None = None,
    *,
    in_place: bool = False,
    active_layer: str | None = None,
    crs: str | None = None,
    geometry_type: str | None = None,
    metadata: list[str] | None = None,
    unset_metadata: list[str] | None = None,
    layer_metadata: list[str] | None = None,
    unset_layer_metadata: list[str] | None = None,
    unset_fid: bool = False,
    format: str | None = None,
) -> VectorDataset: ...
def update_vector(
    src: Any,
    dst: Any,
    *,
    input_layer: str | None = None,
    output_layer: str | None = None,
    key: list[str] | None = None,
    mode: str = "merge",
) -> VectorDataset: ...
def create_raster(
    dst: str | None = None,
    *,
    like: str | os.PathLike[str] | Raster | None = None,
    size: tuple[int, int] | None = None,
    band_count: int | None = None,
    ot: str | None = None,
    crs: str | None = None,
    bbox: Sequence[float] | None = None,
    nodata: float | None = None,
    unset_nodata: bool = False,
    burn: Sequence[float] | None = None,
    metadata: Mapping[str, str] | None = None,
    copy_metadata: bool = False,
    copy_overviews: bool = False,
    overwrite: bool = False,
    format: str | None = None,
    compress: str | None = None,
    tile_size: int | None = None,
    bigtiff: bool = False,
    options: dict[str, str] | None = None,
) -> Raster: ...
def add_overviews(
    path: str,
    levels: Sequence[int] | None = None,
    *,
    min_size: int = 256,
    resampling: str = "nearest",
    external: bool = False,
    compression: str | None = None,
    ignore_cog_layout_break: bool = False,
    progress: Callable[[float], object] | None = None,
) -> list[tuple[int, int]]: ...
def delete_overviews(
    path: str,
    *,
    external: bool = False,
    ignore_cog_layout_break: bool = False,
) -> None: ...
def refresh_overviews(
    path: str,
    levels: Sequence[int] | None = None,
    *,
    resampling: str | None = None,
    bbox: Sequence[Sequence[float]] | None = None,
    like: Sequence[str] | None = None,
    external: bool = False,
    ignore_cog_layout_break: bool = False,
) -> list[tuple[int, int]]: ...
def create_stac_pointcloud(
    src: str | os.PathLike[str] | Sequence[str | os.PathLike[str]],
    dst: str | os.PathLike[str] | None = None,
    *,
    format: Literal["item", "geojson", "ndjson", "parquet", "folder"] | None = None,
    jobs: int | None = None,
    id: str | None = None,
    datetime: str | None = None,
    start_datetime: str | None = None,
    end_datetime: str | None = None,
    collection: str | None = None,
    collection_url: str | None = None,
    properties: dict[str, Any] | None = None,
    a_srs: str | None = None,
    with_proj: bool = False,
    with_pointcloud: bool = False,
    with_classification: bool = False,
    extensions: Sequence[str] | None = None,
    asset_name: str = "data",
    asset_href: str | None = None,
    asset_base_url: str | None = None,
    asset_media_type: str | None = None,
    asset_roles: Sequence[str] | None = None,
    stats: Literal["exact", "none"] = "exact",
    densify_geom: int = 0,
    geom_precision: int | None = None,
) -> dict[str, Any]: ...
def create_stac_raster(
    src: str | os.PathLike[str] | Sequence[str | os.PathLike[str]] | Raster,
    dst: str | os.PathLike[str] | None = None,
    *,
    format: Literal["item", "geojson", "ndjson", "parquet", "folder"] | None = None,
    jobs: int | None = None,
    id: str | None = None,
    datetime: str | None = None,
    start_datetime: str | None = None,
    end_datetime: str | None = None,
    collection: str | None = None,
    collection_url: str | None = None,
    properties: dict[str, Any] | None = None,
    a_srs: str | None = None,
    with_proj: bool = False,
    with_raster: bool = False,
    with_eo: bool = False,
    extensions: Sequence[str] | None = None,
    asset_name: str = "data",
    asset_href: str | None = None,
    asset_base_url: str | None = None,
    asset_media_type: str | None = None,
    asset_roles: Sequence[str] | None = None,
    stats: Literal["exact", "sample", "none"] = "exact",
    densify_geom: int = 0,
    geom_precision: int | None = None,
) -> dict[str, Any]: ...
def validate_cog(
    path: str | os.PathLike[str] | bytes,
    *,
    format: Literal["item", "geojson", "ndjson", "parquet", "folder"] | None = None,
    jobs: int | None = None,
    strict: bool = False,
    profile: str = "rio-cogeo",
    full_check: bool | None = None,
) -> tuple[bool, list[str], list[str]]: ...
def validate_stac(
    src: str | os.PathLike[str] | dict[str, Any],
    *,
    check_links: bool = False,
    download_schemas: bool = False,
) -> dict[str, Any]: ...
def update_raster(
    src: str | os.PathLike[str] | Raster,
    dst: str,
    *,
    resampling: str = "nearest",
    geometry: str | _GeoJSON | None = None,
    geometry_crs: str | None = None,
    no_update_overviews: bool = False,
    error_threshold: float | None = None,
    ignore_cog_layout_break: bool = False,
) -> tuple[int, int, int, int] | None: ...
def edit_raster(
    path: str,
    *,
    crs: str | None = None,
    unset_crs: bool = False,
    geotransform: Sequence[float] | None = None,
    bbox: Sequence[float] | None = None,
    gcps: Sequence[tuple[float, float, float, float, float]] | None = None,
    nodata: float | None = None,
    unset_nodata: bool = False,
    metadata: Mapping[str, str] | None = None,
    unset_metadata: Sequence[str] | None = None,
    unset_all_metadata: bool = False,
    stats: bool = False,
    approx_stats: bool = False,
    unset_stats: bool = False,
    histogram: bool = False,
    ignore_cog_layout_break: bool = False,
) -> None: ...
def move_raster(
    path: str,
    t_srs: str,
    *,
    s_srs: str | None = None,
    error_threshold: float | None = None,
    ignore_cog_layout_break: bool = False,
) -> dict[str, Any]: ...
@final
class DatasetIndex:
    """A polygon footprint index with GTI metadata."""
    @property
    def count(self) -> int: ...
    @property
    def layer(self) -> Layer: ...
    @property
    def metadata(self) -> dict[str, str]: ...
    def to_bytes(self, filename: str = "index.gpkg", *, format: str | None = None) -> bytes: ...
    def write(self, path: str, *, format: str | None = None, overwrite: bool = False) -> None: ...

def raster_index(sources: Any, dst: str | None = None, **kwargs: Any) -> DatasetIndex:
    """Create raster extent polygons; keyword options use CLI names with underscores."""
    ...

def raster_tiles(
    source: str | os.PathLike[str] | Raster,
    output: str | os.PathLike[str],
    *,
    resume: bool = False,
    dry_run: bool = False,
    **kwargs: Any,
) -> dict[str, Any]:
    """Plan or write separate raster tiles, with nested grid options."""
    ...

def retile(
    sources: str | os.PathLike[str] | Raster | Sequence[str | os.PathLike[str] | Raster],
    output: str | os.PathLike[str],
    *,
    resume: bool = False,
    dry_run: bool = False,
    **kwargs: Any,
) -> dict[str, Any]:
    """Retile mosaics into overlapping files and recursive pyramid levels."""
    ...

def vector_index(sources: Any, dst: str | None = None, **kwargs: Any) -> DatasetIndex:
    """Create source layer envelope polygons, retaining original layer indexes."""
    ...

def blend(
    src: str | Raster,
    overlay: str | Raster,
    dst: str | None = None,
    *,
    operator: str = "src-over",
    opacity: int = 100,
    format: str | None = None,
    compress: str | None = None,
    tile_size: int | None = None,
    bigtiff: bool = False,
    options: dict[str, str] | None = None,
) -> Raster:
    """Blends equal-sized Byte images, with GDAL operators and opacity 0..100."""
    ...

def gpkg_repack(path: str | os.PathLike[str]) -> dict[str, Any]: ...
def gpkg_repack_bytes(data: bytes) -> bytes: ...
def import_interlis_gpkg(
    src: str | os.PathLike[str],
    dst: str | os.PathLike[str],
    *,
    epsg: int | None = None,
    models: Sequence[str | os.PathLike[str]] | None = None,
    ili2db: bool = False,
) -> dict[str, Any]:
    """Import an INTERLIS 2.3 (XTF) file as a GeoPackage with Related Tables relations.

    `models` are INTERLIS model files (`.ili`) or directories of them: with them the columns take
    the types of the model. `ili2db` writes the layout of ili2gpkg instead.
    """

class _StoredTable(TypedDict):
    name: str
    kind: Literal["rowid", "without rowid", "virtual"]
    columns: list[tuple[str, str]]
    rowid_column: str | None
    sql: str

_StoredValue: TypeAlias = int | float | str | bytes | None

@final
class GpkgTables:
    """A GeoPackage or SQLite database opened to read its stored tables."""

    @property
    def encoding(self) -> Literal["UTF-8", "UTF-16le", "UTF-16be"]: ...
    def tables(self) -> list[_StoredTable]: ...
    def rows(self, table: str) -> StoredRows: ...

@final
class StoredRows:
    """The rows of a stored table: `(rowid, values)` tuples, in rowid order."""

    @property
    def table(self) -> str: ...
    def __iter__(self) -> StoredRows: ...
    def __next__(self) -> tuple[int, tuple[_StoredValue, ...]]: ...

def open_gpkg_tables(
    source: str | os.PathLike[str] | bytes,
    *,
    max_rows: int | None = None,
    max_record_bytes: int | None = None,
    max_row_bytes: int | None = None,
    max_total_bytes: int | None = None,
    max_schema_bytes: int | None = None,
) -> GpkgTables: ...
def mosaic_multidim(
    sources: Sequence[MultidimDataset | str | os.PathLike[str] | bytes | dict[str, bytes]],
    dst: str | os.PathLike[str] | None = None,
    *,
    arrays: Sequence[str] | None = None,
) -> MultidimDataset: ...

_PaletteSource: TypeAlias = Raster | str | os.PathLike[str] | bytes | Sequence[Sequence[int]]

def read_color_table(source: _PaletteSource, filename: str | None = None) -> list[list[int]]: ...
def rgb_to_palette(
    src: Raster | str | os.PathLike[str],
    dst: str | None = None,
    *,
    color_count: int = 256,
    bit_depth: int = 5,
    dither: bool = True,
    color_map: _PaletteSource | None = None,
    output_nodata: int | None = None,
    mask: NDArray[np.uint8] | None = None,
    format: str | None = None,
    compress: str | None = None,
    tile_size: int | None = None,
    bigtiff: bool = False,
    options: dict[str, str] | None = None,
    overwrite: bool = False,
) -> Raster: ...
def palette_to_rgb(
    src: Raster | str | os.PathLike[str],
    dst: str | None = None,
    *,
    rgba: bool = False,
    format: str | None = None,
    compress: str | None = None,
    tile_size: int | None = None,
    bigtiff: bool = False,
    options: dict[str, str] | None = None,
    overwrite: bool = False,
) -> Raster: ...
def attach_palette(
    src: Raster | str | os.PathLike[str],
    color_map: _PaletteSource,
    dst: str | None = None,
    *,
    format: str | None = None,
    compress: str | None = None,
    tile_size: int | None = None,
    bigtiff: bool = False,
    options: dict[str, str] | None = None,
    overwrite: bool = False,
) -> Raster: ...
def identify(
    sources: str | os.PathLike[str] | Iterable[str | os.PathLike[str]] | bytes,
    *,
    filename: str | None = None,
    recursive: bool = False,
    force_recursive: bool = False,
    deep: bool = False,
    report_failures: bool = False,
) -> list[dict[str, Any]]:
    """Return named records as a list, including for one upload.

    JavaScript's single-upload API returns format metadata or null instead.
    """
    ...

def dataset_files(
    source: str | os.PathLike[str], *, format: str | None = None
) -> dict[str, Any]: ...
def dataset_copy(
    source: str | os.PathLike[str],
    destination: str | os.PathLike[str],
    *,
    format: str | None = None,
    overwrite: bool = False,
    allow_external_references: bool = False,
) -> dict[str, Any]: ...
def dataset_rename(
    source: str | os.PathLike[str],
    destination: str | os.PathLike[str],
    *,
    format: str | None = None,
    overwrite: bool = False,
    allow_external_references: bool = False,
) -> dict[str, Any]: ...
def dataset_delete(
    sources: str | os.PathLike[str] | Iterable[str | os.PathLike[str]], *, format: str | None = None
) -> list[dict[str, Any]]: ...
def parquet_create_metadata(
    inputs: Sequence[str | os.PathLike[str]],
    output: str | os.PathLike[str],
    *,
    overwrite: bool = False,
) -> dict[str, Any]: ...
def check_dataset(
    source: str | os.PathLike[str] | bytes,
    *,
    filename: str | None = None,
    overviews: bool = False,
    masks: bool = False,
) -> dict[str, int]: ...

class _SozipReport(TypedDict):
    added: int
    seek_optimized: int
    bytes: int

class _SozipMember(TypedDict):
    name: str
    size: int
    compressed_size: int
    modified: int | None
    method: int
    sozip_chunk_size: int | None
    properties: list[str]

class _SozipValidation(TypedDict):
    valid: bool
    sozip_files: list[str]
    messages: list[str]
    errors: list[str]

def sozip_create(
    inputs: list[str] | tuple[str, ...],
    output: str,
    *,
    enable: Literal["auto", "yes", "no"] = "auto",
    chunk_size: int = 32768,
    min_file_size: int = 1048576,
    overwrite: bool = False,
    recursive: bool = False,
    junk_paths: bool = False,
    content_type: str | None = None,
) -> _SozipReport:
    """Create a Seek-Optimized ZIP archive, like `gdal vsi sozip create`."""
    ...

def sozip_optimize(
    input: str,
    output: str,
    *,
    enable: Literal["auto", "yes", "no"] = "auto",
    chunk_size: int = 32768,
    min_file_size: int = 1048576,
    overwrite: bool = False,
) -> _SozipReport:
    """Rewrite a zip archive as a SOZip archive, like `gdal vsi sozip optimize`."""
    ...

def sozip_list(input: str) -> list[_SozipMember]:
    """List a zip archive's members with their SOZip status, like `gdal vsi sozip list`."""
    ...

def sozip_validate(input: str) -> _SozipValidation:
    """Validate a zip archive and its SOZip indexes, like `gdal vsi sozip validate`."""
    ...

def validate_gpkg(
    path: str | os.PathLike[str] | bytes,
    *,
    full_check: bool = False,
    strict: bool = False,
    unicode_case: bool = False,
) -> dict[str, Any]: ...
def clip_raster(
    src: _RasterSource,
    dst: str | None = None,
    *,
    bbox: Sequence[float] | None = None,
    bbox_crs: str | None = None,
    geometry: str | _GeoJSON | None = None,
    geometry_crs: str | None = None,
    like: Any = None,
    like_layer: str | None = None,
    like_where: str | None = None,
    like_sql: str | None = None,
    only_bbox: bool = False,
    allow_bbox_outside_source: bool = False,
    add_alpha: bool = False,
    format: str | None = None,
    compress: str | None = None,
    tile_size: int | None = None,
    bigtiff: bool = False,
    options: Mapping[str, str] | None = None,
) -> Raster:
    """Clip a raster to a bbox or polygon, as `gdal raster clip`."""

def clip_vector(
    src: Any,
    *,
    bbox: Sequence[float] | None = None,
    geometry: str | _GeoJSON | None = None,
    like: Any = None,
    crs: str | None = None,
    layer: str | None = None,
    like_layer: str | None = None,
    like_where: str | None = None,
    like_sql: str | None = None,
) -> Layer:
    """Clip vector features to a bbox, polygon or vector/raster template."""

def check_coverage(
    src: Any,
    *,
    maximum_gap_width: float = 0.0,
    include_valid: bool = False,
    layer: str | None = None,
) -> Layer:
    """Invalid coverage edges, retaining CRS; XY diagnostics, empty schema and new IDs."""
    ...

@overload
def simplify_coverage(
    src: Any,
    tolerance: float,
    *,
    preserve_boundary: bool = False,
    layer: str | None = None,
    active_layer: None = None,
) -> Layer: ...
@overload
def simplify_coverage(
    src: Any,
    tolerance: float,
    *,
    preserve_boundary: bool = False,
    layer: None = None,
    active_layer: str,
) -> VectorDataset: ...
def layer_algebra(
    src: Any,
    method: Any,
    operation: str,
    *,
    layer: str | None = None,
    method_layer: str | None = None,
    keep_lower_dimension_geometries: bool = True,
    input_prefix: str | None = None,
    method_prefix: str | None = None,
) -> Layer:
    """Attribute-preserving planar XY layer algebra, with matching input CRS."""
    ...

@overload
def spatial_join(
    left: Any,
    right: Any,
    dst: None = None,
    *,
    predicate: Literal["intersects", "within", "contains"] = "intersects",
    how: Literal["inner", "left"] = "inner",
    layer: str | None = None,
    right_layer: str | None = None,
) -> Layer: ...
@overload
def spatial_join(
    left: Any,
    right: Any,
    dst: str,
    *,
    predicate: Literal["intersects", "within", "contains"] = "intersects",
    how: Literal["inner", "left"] = "inner",
    layer: str | None = None,
    right_layer: str | None = None,
) -> None: ...
@final
class PipelineResult:
    @property
    def dataset(self) -> Raster | VectorDataset | None: ...
    @property
    def output_names(self) -> list[str]: ...
    def output_bytes(self) -> dict[str, bytes]: ...
    def write_outputs(self) -> None: ...

def pipeline(
    command: str,
    inputs: dict[str, Any] | None = None,
    *,
    write: bool = False,
    base_file: str | None = None,
    input_kind: Literal["auto", "raster", "vector"] | None = None,
    allow_saved_outputs: bool = False,
) -> PipelineResult: ...
@overload
def clean_coverage(
    src: Any,
    *,
    snapping_distance: float = -1.0,
    merge_strategy: Literal[
        "longest-border", "max-area", "min-area", "min-index"
    ] = "longest-border",
    maximum_gap_width: float = 0.0,
    layer: str | None = None,
    active_layer: None = None,
) -> Layer: ...
@overload
def clean_coverage(
    src: Any,
    *,
    snapping_distance: float = -1.0,
    merge_strategy: Literal[
        "longest-border", "max-area", "min-area", "min-index"
    ] = "longest-border",
    maximum_gap_width: float = 0.0,
    layer: None = None,
    active_layer: str,
) -> VectorDataset: ...
def rpftoc_create(
    input: str | os.PathLike[str],
    output: str | os.PathLike[str] | None = None,
    *,
    scale: int | None = None,
    producer_id: str = "TERRI",
    producer_name: str = "Terrio",
    country_code: str = "",
    classification: str = "U",
    overwrite: bool = False,
) -> dict[str, int]: ...
def rpftoc_bytes(
    frames: Sequence[tuple[str, bytes]],
    *,
    scale: int | None = None,
    producer_id: str = "TERRI",
    producer_name: str = "Terrio",
    country_code: str = "",
    classification: str = "U",
) -> bytes: ...
def contour(
    src: str | os.PathLike[str] | Raster,
    *,
    band: int = 1,
    interval: float | None = None,
    offset: float = 0.0,
    exp_base: float | None = None,
    levels: Sequence[float | str] | None = None,
    nodata: float | None = None,
    ignore_nodata: bool = False,
    with_z: bool = False,
    field_name: str = "ELEV",
    polygons: bool = False,
    min_field_name: str = "ELEV_MIN",
    max_field_name: str = "ELEV_MAX",
    layer_name: str = "contour",
) -> Layer:
    """Extract contour lines, or polygons between levels, reading the raster in strips of rows.

    Options match the shared engine; `polygons=True` writes the bands between consecutive levels
    (`gdal_contour -p`). Fixed `levels` may start with "min" and end with "max" for the range.
    """
    ...

def footprint(
    src: str | os.PathLike[str] | Raster,
    *,
    bands: Sequence[int] | None = None,
    intersection: bool = False,
    mask: str | os.PathLike[str] | Raster | None = None,
    singlepart: bool = False,
    attributes: Mapping[str, str] | None = None,
) -> Layer:
    """Return valid-data polygons; omitted/empty bands selects every band (union by default)."""
    ...

def buffer(
    src: Any, distance: float, *, quadrant_segments: int = 30, layer: str | None = None
) -> Layer:
    """Planar buffers of one vector layer, preserving attributes, IDs and CRS."""
    ...

def dissolve(src: Any, *, fields: Sequence[str] | None = None, layer: str | None = None) -> Layer:
    """Dissolve one vector layer, optionally grouped by field names."""
    ...

def check_geometry(src: Any, *, layer: str | None = None) -> Layer:
    """Annotate one layer with is_valid and valid_reason fields."""
    ...

def make_valid(src: Any, *, layer: str | None = None) -> Layer:
    """Repair invalid geometries in one layer, preserving attributes and IDs."""
    ...

def zonal_stats(
    zones: _VectorSource,
    rasters: str
    | os.PathLike[str]
    | Raster
    | dict[str, Any]
    | Sequence[str | os.PathLike[str] | Raster | dict[str, Any]]
    | _SupportsToDictRecords,
    *,
    bands: Sequence[int] | None = None,
    prefixes: Sequence[str] | None = None,
    stats: Sequence[str] | None = None,
    all_touched: bool = False,
    t_srs: str | None = None,
    decimal_places: int | None = None,
    layer: str | None = None,
    fractional: bool = False,
    weights: str | os.PathLike[str] | Raster | None = None,
    weight_band: int = 1,
) -> Layer:
    """Summarize bands for polygon zones; rasters are read lazily, by block.

    ``bands`` are the bands of each raster, numbered from 1: every band by default, as ``gdal
    raster zonal-stats`` takes them.
    ``rasters`` items are paths or ``Raster`` objects, or labelled dicts with keys
    ``raster`` (required), ``time``, ``label`` and ``band`` (or a pandas DataFrame with
    those columns; None and NaN are missing values). Labelled fields are named
    ``TIME_LABEL_STATISTIC``, or ``TIME_LABEL_bN_STATISTIC`` for a label over several
    bands (a dict without ``band`` takes ``bands``, or every band when ``bands`` is ``None``);
    dicts naming the path or Raster of an earlier item or dict share its read.
    Statistics: count, min, max, mean, sum, stddev, variance, cv, median, quantile_P (P from 0
    to 100), mode (majority), minority, variety, valid_fraction (the share of the zone covered
    by valid pixels), frac_V (the share of the zone equal to the value V, such as frac_41), and
    weighted_mean, weighted_sum, weighted_stddev with ``weights``.
    Field-name collisions receive _2, _3, etc. suffixes.
    """
    ...
@final
class ZonalReducer:
    """Zonal statistics of arrays you produce strip by strip.

    Results equal ``zonal_stats`` over a raster holding the same values. The zones are
    computed once for the grid; each ``stream()`` then reduces one band, fed the
    ``windows()`` in order. ``stats`` are those of ``zonal_stats``, the weighted ones taking each
    window's weights in ``ZonalStream.add``; ``t_srs`` and ``decimal_places`` are not supported
    (the results are unrounded arrays).
    """

    def __new__(
        cls,
        zones: _VectorSource,
        width: int,
        height: int,
        transform: Sequence[float],
        crs: str | None = None,
        *,
        stats: Sequence[str] | None = None,
        all_touched: bool = False,
        fractional: bool = False,
        layer: str | None = None,
        strip_rows: int | None = None,
    ) -> ZonalReducer: ...
    def windows(self) -> list[_Window]:
        """The windows to supply, in order, as ``(x, y, width, height)``.

        Strips of ``strip_rows`` rows holding zone pixels, cropped to the rows and columns of those
        pixels.
        ``strip_rows`` defaults to terrio's strip size for one float64 band of this width; give a
        tiled source's block height to read each block once.
        """
        ...
    @property
    def retained_bytes(self) -> int:
        """Estimate peak retained bytes per stream, including overlaps and fractional sorting.

        Returns:
            int: Retained value storage, excluding pixels, results, indexes and allocator overhead.
        """
        ...
    @property
    def feature_count(self) -> int: ...
    @property
    def stats(self) -> list[str]: ...
    def stream(self, nodata: float | None = None) -> ZonalStream:
        """A reduction of one band over ``windows()``.

        Pixels equal to ``nodata``, or not finite, are left out.
        """
        ...

@final
class ZonalStream:
    def add(
        self,
        window: int,
        array: NDArray[Any],
        weights: NDArray[Any] | None = None,
        weight_nodata: float | None = None,
    ) -> None:
        """Add window number ``window``, in order.

        A 2-D integer, float32, float64 or bool array of shape ``(height, width)``, of
        any strides. A wrong window, shape or dtype raises ``InvalidArgumentError`` and
        leaves the stream unchanged; an ``InternalError`` ends the stream.

        Weighted statistics need ``weights``, an array of the same shape: a weight equal to
        ``weight_nodata`` or not finite makes the zone's weighted statistics NaN, and a
        negative one raises ``InvalidArgumentError`` and ends the stream.
        """
        ...
    def finish(self) -> dict[str, NDArray[Any]]:
        """One array per statistic, a value per zone feature.

        int64 for ``count`` (unless fractional) and ``variety``, float64 (NaN for null) for the
        others. With windows missing, raises ``InvalidArgumentError`` and the stream takes them
        still.
        """
        ...

def singlepart(src: Any, *, layer: str | None = None) -> Layer:
    """Split multipart/collection geometry recursively; output IDs start at one."""
    ...

def centroid(src: Any, *, layer: str | None = None) -> Layer:
    """Planar XY centroids, preserving attributes, feature IDs and CRS."""
    ...

def vertices(src: Any, *, layer: str | None = None) -> Layer:
    """Extract every vertex as a Point feature with `source_fid` and `vertex_index`."""
    ...

def clean(src: Any, *, snap_grid: float = 0.0, layer: str | None = None) -> Layer:
    """Clean geometries and repair invalid polygons, optionally snapping to `snap_grid`."""
    ...

def overlay(
    a: Any,
    b: Any,
    operation: str = "intersection",
    *,
    layer: str | None = None,
    overlay_layer: str | None = None,
) -> Layer:
    """Polygon overlay (`intersection`, `union`, `difference`, `symmetric-difference`/`xor`)."""
    ...

def sample(
    points: _VectorSource,
    rasters: str | os.PathLike[str] | Raster | Sequence[str | os.PathLike[str] | Raster],
    *,
    bands: Sequence[int] | None = None,
    prefixes: Sequence[str] | None = None,
    dst_srs: str | None = None,
    decimal_places: int | None = None,
    layer: str | None = None,
) -> Layer:
    """Sample one or more raster bands at vector points (nearest-neighbour)."""
    ...
@final
class SpectralCube:
    """A lazy hyperspectral data cube with wavelengths, georeferencing and sensor metadata."""

    def info(self) -> dict[str, Any]: ...
    @property
    def sensor(self) -> str: ...
    @property
    def variable(self) -> str: ...
    @property
    def shape(self) -> tuple[int, int, int]: ...
    @property
    def bands(self) -> int: ...
    @property
    def rows(self) -> int: ...
    @property
    def cols(self) -> int: ...
    @property
    def wavelengths_nm(self) -> list[float]: ...
    @property
    def fwhm_nm(self) -> list[float] | None: ...
    @property
    def good_wavelengths(self) -> list[bool] | None: ...
    @property
    def crs(self) -> str | None: ...
    @property
    def geo_transform(self) -> tuple[float, float, float, float, float, float] | None: ...
    @property
    def has_swath_coords(self) -> bool: ...
    @property
    def orthorectified(self) -> bool: ...
    @property
    def nodata(self) -> float | None: ...
    @property
    def attributes(self) -> dict[str, Any]: ...
    def x_coords(self) -> NDArray[np.float64] | None: ...
    def y_coords(self) -> NDArray[np.float64] | None: ...
    def swath_coords(self) -> tuple[NDArray[np.float64], NDArray[np.float64]] | None: ...
    def elevation(self) -> NDArray[np.float32] | None: ...
    def select_band_indices(self, indices: Sequence[int]) -> SpectralCube: ...
    def select_wavelengths(
        self, wavelengths: Sequence[float], method: str = "nearest"
    ) -> SpectralCube: ...
    def select_wavelength_range(self, min_nm: float, max_nm: float) -> SpectralCube: ...
    def crop_bbox(self, xmin: float, ymin: float, xmax: float, ymax: float) -> SpectralCube: ...
    def read(self) -> NDArray[np.float32]: ...
    def read_band(self, index: int) -> NDArray[np.float32]: ...
    def extract_pixel(self, row: int, col: int) -> dict[str, Any]: ...
    def extract_point(self, lat: float, lon: float) -> dict[str, Any]: ...
    def to_raster(self) -> Raster: ...
    def write_raster(
        self,
        dst: str | os.PathLike[str],
        *,
        driver: str | None = None,
        compress: str | None = None,
        tile_size: int | None = None,
        bigtiff: bool = False,
    ) -> None: ...
    def to_multidim(self) -> MultidimDataset: ...
    def write_netcdf(self, dst: str | os.PathLike[str]) -> None: ...
    def write_zarr(self, dst: str | os.PathLike[str]) -> None: ...
    def to_netcdf_bytes(self) -> bytes: ...

def open_hyperspectral(
    src: str | os.PathLike[str] | bytes,
    *,
    sensor: str | None = None,
    ortho: bool = True,
    variable: str | None = None,
    product: str | None = None,
    group: str | None = None,
    wavelengths: Sequence[float] | None = None,
    fwhm: Sequence[float] | None = None,
    stac_item_json: str | None = None,
    stac_url: str | None = None,
    metadata_xml: str | None = None,
    filename: str | None = None,
) -> SpectralCube:
    """Open a hyperspectral scene from a local path, remote URL, or in-memory bytes."""
    ...

def detect_hyperspectral_sensor(src: str | os.PathLike[str]) -> str:
    """Auto-detect the hyperspectral sensor name from a file path or URL."""
    ...

def unpack_emit_band_mask(packed: NDArray[np.uint8], out_bands: int = 285) -> NDArray[np.uint8]:
    """Unpack a bit-packed EMIT L2A band mask into (rows, cols, out_bands)."""
    ...

def build_emit_quality_mask(
    mask: NDArray[np.float32], quality_bands: Sequence[int]
) -> NDArray[np.bool_]:
    """Build a boolean quality mask from an EMIT L2A mask cube.

    Flags a pixel (``True``) when any selected band is strictly positive (``> 0.0``); fill values
    (such as ``-9999.0`` or ``NaN``) neither set nor clear other selected flags,
    and pixels whose selected bands are all ``0.0`` or fill return ``False``.
    """
    ...
@final
class NetcdfWriter:
    @staticmethod
    def create(
        destination: str | os.PathLike[str],
        schema: MultidimDataset | dict[str, Any],
        *,
        deflate: int | None = None,
    ) -> NetcdfWriter: ...
    @staticmethod
    def open_update(source: str | os.PathLike[str]) -> NetcdfWriter: ...
    def write_window(self, array: str, start: Sequence[int], data: Any) -> None: ...
    def append(self, dimension: str, batches: dict[str, Any]) -> None: ...
    def close(self) -> None: ...
    def __enter__(self) -> NetcdfWriter: ...
    def __exit__(self, exception_type: Any, _exception: Any, _traceback: Any) -> None: ...
