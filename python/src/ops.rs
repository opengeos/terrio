//! Module-level functions: opening, writing, information, conversion and the processing
//! operations, with keyword arguments named after the command-line options.

use crate::Detach;
use crate::raster::GcpTuple;
use crate::raster::{PyRaster, write_options};
use crate::vector::{PyLayer, PyVectorDataset, arrow_data, layers_from_object};
use crate::{PyResultExt, invalid};
use numpy::{PyArray1, PyArrayMethods, PyUntypedArray};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyBytes, PyDict, PyString, PyTuple};
use std::sync::Arc;
use terrio::crs::{SpatialRef, TransformOptions, Transformer};
use terrio::formats::VectorDriver;
use terrio::ops::Resampling;
use terrio::ops::mosaic::{MosaicOptions, MosaicSource, ResolutionStrategy};
use terrio::ops::overview::OverviewSelection;
use terrio::ops::polygonize::PolygonizeOptions;
use terrio::ops::rasterize::{Grid, MergeAlg, RasterizeOptions};
use terrio::ops::translate::{Scale, Size, TranslateOptions};
use terrio::ops::vector_filter::{GeometryConversion, VectorTranslateOptions, WriteMode};
use terrio::ops::warp::{AlphaBand, Cutline, Nodata, ProgressCallback, RegionWarp, WarpOptions, window as warp_window};
use terrio::raster::RasterData;
use terrio::{DataType, Dataset, RasterDataset, VectorOpenOptions, VectorWriteOptions, WholeDataset, Window, WindowOptions};

/// Registers the functions in the module.
pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(open, m)?)?;
    m.add_function(wrap_pyfunction!(open_raster, m)?)?;
    m.add_function(wrap_pyfunction!(open_catalog, m)?)?;

    m.add_function(wrap_pyfunction!(open_vrt, m)?)?;
    m.add_function(wrap_pyfunction!(open_vector, m)?)?;
    m.add_function(wrap_pyfunction!(open_bytes, m)?)?;
    m.add_function(wrap_pyfunction!(list_layers, m)?)?;
    m.add_function(wrap_pyfunction!(info, m)?)?;
    m.add_function(wrap_pyfunction!(drivers, m)?)?;
    m.add_function(wrap_pyfunction!(write_raster, m)?)?;
    m.add_function(wrap_pyfunction!(write_netcdf_groups, m)?)?;
    m.add_function(wrap_pyfunction!(write_vector, m)?)?;
    m.add_function(wrap_pyfunction!(convert, m)?)?;
    m.add_function(wrap_pyfunction!(sql, m)?)?;
    m.add_function(wrap_pyfunction!(rasterize, m)?)?;
    m.add_function(wrap_pyfunction!(polygonize, m)?)?;
    m.add_function(wrap_pyfunction!(transform_points, m)?)?;
    m.add_function(wrap_pyfunction!(transform_bounds, m)?)?;
    m.add_function(wrap_pyfunction!(default_grid_search_paths, m)?)?;
    m.add_function(wrap_pyfunction!(set_grid_search_paths, m)?)?;
    m.add_function(wrap_pyfunction!(confine_grid_search_paths, m)?)?;
    m.add_function(wrap_pyfunction!(register_grid, m)?)?;
    m.add_function(wrap_pyfunction!(reset_grid_cache, m)?)?;
    m.add_function(wrap_pyfunction!(set_network_enabled, m)?)?;
    m.add_function(wrap_pyfunction!(list_crs, m)?)?;
    m.add_function(wrap_pyfunction!(translate, m)?)?;
    m.add_function(wrap_pyfunction!(warp, m)?)?;
    m.add_function(wrap_pyfunction!(mosaic, m)?)?;
    m.add_class::<PyRegionWarp>()?;
    m.add_function(wrap_pyfunction!(_check_sum_window, m)?)?;
    m.add_function(wrap_pyfunction!(_window_converts, m)?)?;
    m.add("_SUM_AUTO_OVERVIEW", terrio::ops::warp::SUM_AUTO_OVERVIEW)?;
    Ok(())
}

/// Vector write options from a driver name.
pub(crate) fn vector_write_options(driver: Option<&str>) -> PyResult<VectorWriteOptions> {
    let driver = driver.map(|d| VectorDriver::from_name(d).ok_or_else(|| invalid(format!("unknown vector format '{d}'")))).transpose()?;
    Ok(VectorWriteOptions { driver, ..Default::default() })
}

/// Vector write options from a driver name and layer creation options, as `--lco` sets them,
/// for the output at `path`. Names are case-insensitive and must not repeat (see
/// `VectorWriteOptions::set_creation_options`).
pub(crate) fn layer_write_options(
    driver: Option<&str>,
    path: &str,
    creation_options: Option<std::collections::BTreeMap<String, String>>,
) -> PyResult<VectorWriteOptions> {
    let mut options = vector_write_options(driver)?;
    options.set_creation_options(path, creation_options.unwrap_or_default()).py()?;
    Ok(options)
}

pub(crate) fn parse_cityjson_version(value: Option<&str>) -> PyResult<Option<terrio::CityJsonVersion>> {
    value.map(str::parse).transpose().py()
}

pub(crate) fn parse_citygml_version(value: Option<&str>) -> PyResult<Option<terrio::CityGmlVersion>> {
    value.map(str::parse).transpose().py()
}

pub(crate) fn parse_citygml_lod0_surface(value: Option<&str>) -> PyResult<Option<terrio::CityGmlLod0Surface>> {
    value.map(str::parse).transpose().py()
}

/// Wraps a dataset in its Python class.
fn whole_to_py(py: Python<'_>, ds: WholeDataset) -> PyResult<Py<PyAny>> {
    Ok(match ds {
        WholeDataset::Raster(r) => Py::new(py, PyRaster { inner: *r })?.into_any(),
        WholeDataset::Vector(v) => Py::new(py, PyVectorDataset::new(py, v)?)?.into_any(),
    })
}

pub(crate) fn srs(s: Option<&str>) -> PyResult<Option<SpatialRef>> {
    s.map(SpatialRef::parse_literal).transpose().py()
}

pub(crate) fn write_mode(append: bool, overwrite: bool) -> PyResult<WriteMode> {
    match (append, overwrite) {
        (true, true) => Err(invalid("append and overwrite exclude each other")),
        (true, false) => Ok(WriteMode::Append),
        (false, true) => Ok(WriteMode::Overwrite),
        (false, false) => Ok(WriteMode::Create),
    }
}

pub(crate) fn data_type(name: &str) -> PyResult<DataType> {
    DataType::from_str(name).ok_or_else(|| invalid(format!("unknown data type '{name}'")))
}

/// Opens a dataset, raster or vector, detecting its format.
///
/// The whole dataset is read into memory, a raster with its mask (`Raster.read_mask`); use `open_raster(path, lazy=True)` to read GeoTIFFs by
/// window.
///
/// Args:
///     path: A local path, an `http(s)://`, `s3://`, `gs://` or `az://` URL, a zip archive
///         (`archive.zip` or `archive.zip!inner/path`), or a GDAL `/vsi...` path.
///
/// Returns:
///     Raster | VectorDataset: The dataset.
///
/// Raises:
///     NotFoundError: If the file does not exist.
///     UnsupportedError: If the format is not recognized.
#[pyfunction]
fn open(py: Python<'_>, path: &str) -> PyResult<Py<PyAny>> {
    // Warnings are issued whether the open succeeds or not, so none is left for a later call.
    let ds = crate::with_warnings(py, || terrio::open_whole(path))?;
    whole_to_py(py, ds)
}

/// Opens a serialized VRT with source names mapped to file bytes or paths.
/// Every referenced source, including masks and RPC DEMs, must be supplied.
/// Missing map entries never fall back to filesystem or network access. A source
/// given as bytes that is itself a VRT is opened against the same map; bytes of a
/// STAC, STACTA or STACIT document are refused. Only referenced entries are opened;
/// pixel windows remain lazy. This also supports VRTs referring to uploaded
/// GeoTIFFs without writing those files beside the XML.
#[pyfunction]
fn open_vrt(py: Python<'_>, xml: &str, sources: &Bound<'_, PyDict>) -> PyResult<PyRaster> {
    use terrio::ops::vrt::SuppliedSource;
    let mut supplied = std::collections::HashMap::new();
    for (name, value) in sources.iter() {
        let name = name.extract::<String>()?;
        let source = if let Ok(bytes) = value.cast::<PyBytes>() {
            SuppliedSource::Bytes(bytes.as_bytes().to_vec())
        } else {
            let path = value.extract::<std::path::PathBuf>()?;
            SuppliedSource::Path(path.to_str().ok_or_else(|| invalid("source paths must be UTF-8"))?.to_string())
        };
        supplied.insert(name, source);
    }
    let inner = py.detach_result(|| terrio::ops::vrt::VirtualRaster::open_supplied(xml, &supplied)).py()?;
    Ok(PyRaster { inner })
}

/// Opens a raster.
///
/// Args:
///     path: The raster's path or URL, as for `open`.
///     lazy: Read only the headers now and pixels on demand, by window. GeoTIFFs (and COGs,
///         local or remote, fetched with HTTP range requests) are read in place, and so are
///         SRTM tiles (local or remote), local raw-layout rasters (EHdr, ENVI, SAGA, ERS, Idrisi
///         and Surfer 6 grids), JPEG 2000, GRIB and Zarr. Other formats, and remote raw-layout
///         rasters other than SRTM tiles, are read whole either way. The raster has the file's
///         mask (`Raster.read_mask`) in both cases.
///
/// Returns:
///     Raster: The raster.
///
/// Raises:
///     UnsupportedError: If the dataset is not a raster.
///     ResourceLimitError: If the raster declares more than `TERRIO_MAX_DECLARED_BYTES` (width x
///         height x bands x bytes per sample) or `TERRIO_MAX_BANDS` allow, when they are set; or,
///         read whole, a GeoTIFF the process cannot hold, refused before it is allocated.
///
/// Warns:
///     UserWarning: If the raster declares a CRS terrio cannot represent (it then has none).
#[pyfunction]
#[pyo3(signature = (path, lazy=false))]
fn open_raster<'py>(py: Python<'py>, path: &str, lazy: bool) -> PyResult<Bound<'py, PyRaster>> {
    if lazy {
        let (resolved, can_reopen) = terrio::vfs::absolutize_reader_path(path);
        // The primary opens the name as given, so its file list reports the file as it was named.
        let mut r = crate::with_warnings(py, || terrio::open_raster_lazy(path))?;
        // Another thread may `chdir` while the open is detached, binding the primary to another
        // directory than `resolved`: spare readers reopen the pinned path only when the name still
        // resolves to it after the open.
        let can_reopen = can_reopen && terrio::vfs::absolutize_reader_path(path) == (resolved.clone(), true);
        let shared_template = r.try_clone_pinned();
        let lazy = r.is_lazy();
        let r = Bound::new(py, PyRaster { inner: r })?;
        // Reads that overlap clone the already-open handle when supported (keeping netCDF/HDF5
        // spare readers pinned to the same file revision) or open another reader of the pinned
        // path; a raster read whole into memory once is not opened again.
        let readers = match shared_template {
            Some(template) if lazy => Some(crate::raster::Readers::from_template(template)),
            _ if lazy && can_reopen => crate::raster::Readers::new(&resolved),
            _ => None,
        };
        if let Some(readers) = readers {
            r.setattr(pyo3::intern!(py, "_readers"), readers)?;
        }
        return Ok(r);
    }
    let inner = crate::with_warnings(py, || terrio::LazyRaster::open_whole(path))?;
    Bound::new(py, PyRaster { inner })
}

/// Opens a vector dataset.
///
/// Args:
///     path: The dataset's path or URL, as for `open`.
///     layers: Only these layers (names). `None` reads them all.
///     bbox: Only the features whose bounding box intersects this rectangle `(min_x, min_y,
///         max_x, max_y)`, in the layer's CRS. GeoPackages find them through their R-tree
///         index, FlatGeobuf files with a spatial index through it (by range requests when
///         remote) and GeoParquet files through their bounding-box columns, without reading the
///         other features; a shapefile at a URL with a `.shx` and a `.qix` is read by range
///         requests, the `.qix` nodes, then the records found and their `.dbf` rows; unindexed
///         FlatGeobuf files and other formats are read whole, then filtered.
///     options: Driver open options by their GDAL names, as `terrio convert --oo` takes them:
///         the CSV options (`X_POSSIBLE_NAMES`, ...), the Shapefile options (`ENCODING`,
///         `ORGANIZE_POLYGONS`), the tile archive options (`ZOOM_LEVEL`, ...), the GML options
///         (`SWAP_COORDINATES`, `INVERT_AXIS_ORDER_IF_LAT_LONG`, `GML_FIELDTYPES`, `XSD`) and
///         the HECRAS options of HEC-RAS geometry and plan files (`CELL_SUMMARIES`, `TIME_STEP`,
///         ...; see the HEC-RAS page of the documentation).
///
/// Returns:
///     VectorDataset: The dataset.
///
/// Raises:
///     UnsupportedError: If the dataset is not a vector dataset, or the HEC-RAS engine refuses
///         a layer named in `layers`.
///     InvalidArgumentError: If a layer or an open option does not exist.
#[pyfunction]
#[pyo3(signature = (path, layers=None, bbox=None, options=None))]
fn open_vector(
    py: Python<'_>,
    path: &str,
    layers: Option<Vec<String>>,
    bbox: Option<(f64, f64, f64, f64)>,
    options: Option<std::collections::BTreeMap<String, String>>,
) -> PyResult<PyVectorDataset> {
    let mut open = VectorOpenOptions { layers: layers.unwrap_or_default(), spatial_filter: bbox, ..Default::default() };
    set_open_options(&mut open, options)?;
    let options = open;
    // The HECRAS driver reports the layers it leaves out as warnings: issue them as UserWarnings.
    let mut ds = crate::with_warnings(py, || terrio::open_vector(path, &options))?;
    // Formats without a spatial index are read whole: filter them the same way.
    if let Some((x0, y0, x1, y1)) = bbox {
        for layer in &mut ds.layers {
            layer.features.retain(|f| {
                f.geometry.as_ref().and_then(|g| g.bbox()).is_some_and(|b| b.min_x <= x1 && b.max_x >= x0 && b.min_y <= y1 && b.max_y >= y0)
            });
            layer.extent = None;
        }
    }
    PyVectorDataset::new(py, ds)
}

/// Sets driver open options by their GDAL names (`KEY` to `VALUE`).
pub(crate) fn set_open_options(o: &mut VectorOpenOptions, options: Option<std::collections::BTreeMap<String, String>>) -> PyResult<()> {
    for (key, value) in options.unwrap_or_default() {
        if !o.set(&key, &value).py()? {
            return Err(invalid(format!("unknown open option '{key}'")));
        }
    }
    Ok(())
}

/// Opens a dataset from its bytes, such as a download or an upload.
///
/// Args:
///     data: The file's contents.
///     filename: A file name whose extension tells the format, such as `"dem.tif"` or
///         `"parcels.zip"`. Its stem names vector layers.
///     lazy: For GeoTIFFs, decode pixels by window on demand rather than now.
///
/// Returns:
///     Raster | VectorDataset: The dataset.
#[pyfunction]
#[pyo3(signature = (data, filename, lazy=false))]
fn open_bytes(py: Python<'_>, data: Vec<u8>, filename: &str, lazy: bool) -> PyResult<Py<PyAny>> {
    if lazy {
        let r = py.detach_result(|| terrio::memory::open_raster_lazy_bytes(data, filename)).py()?;
        return Ok(Py::new(py, PyRaster { inner: r })?.into_any());
    }
    let ds = crate::with_warnings(py, || terrio::memory::open_whole_bytes(data, filename))?;
    whole_to_py(py, ds)
}

/// Lists the layers of a vector dataset, without reading the features when the format allows.
///
/// Args:
///     path: The dataset's path or URL.
///
/// Returns:
///     list[str]: The layer names.
#[pyfunction]
fn list_layers(py: Python<'_>, path: &str) -> PyResult<Vec<String>> {
    py.detach_result(|| terrio::list_layers(path)).py()
}

/// Summarizes a dataset, as `terrio info --json` does.
///
/// GeoTIFFs (local or remote) are read in place: only their headers are read unless statistics
/// are asked for.
///
/// Args:
///     path: The dataset's path or URL.
///     stats: Compute band statistics (reads every pixel).
///     layers: Only these layers of a vector dataset.
///     hist: Compute band histograms as `gdalinfo -hist` does (each band's `histogram`:
///         `count`, `min`, `max` and `buckets`).
///     options: Vector driver open options by their GDAL names, as for `open_vector`.
///
/// Returns:
///     dict: The summary: driver, size, bands, CRS, extent... for rasters (with the
///     `subdatasets` of netCDF, HDF5 and GeoPackage files); driver and layers
///     (fields, geometry type, feature count, CRS, extent) for vector datasets; header, CRS,
///     dimensions, VLRs and the COPC octree for point clouds (LAS, LAZ, COPC), with
///     classification and return counts when `stats` is true.
#[pyfunction]
#[pyo3(signature = (path, stats=false, layers=None, hist=false, options=None))]
fn info<'py>(
    py: Python<'py>,
    path: &str,
    stats: bool,
    layers: Option<Vec<String>>,
    hist: bool,
    options: Option<std::collections::BTreeMap<String, String>>,
) -> PyResult<Bound<'py, PyAny>> {
    let info_options = terrio::info::InfoOptions { statistics: stats, histogram: hist };
    // An empty options mapping asks for nothing: a raster still gets its summary.
    let vector = layers.is_some() || options.as_ref().is_some_and(|o| !o.is_empty());
    let mut open = VectorOpenOptions { layers: layers.unwrap_or_default(), ..Default::default() };
    set_open_options(&mut open, options)?;
    let summary = crate::with_warnings(py, || {
        if vector {
            let ds = terrio::open_vector(path, &open)?;
            Ok(terrio::info::info(&Dataset::Vector(ds), &info_options))
        } else {
            terrio::info::info_path(path, &info_options)
        }
    })?;
    let text = serde_json::to_string(&summary).map_err(|e| invalid(e.to_string()))?;
    py.import("json")?.call_method1("loads", (text,))
}

/// The formats terrio reads and writes.
///
/// Returns:
///     list[dict]: One entry per driver: `name`, `long_name`, `kind` (`"raster"`, `"vector"`
///     or `"pointcloud"`), `extensions`, `read` and `write`.
#[pyfunction]
fn drivers<'py>(py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
    let text = serde_json::to_string(&terrio::formats::all_drivers()).map_err(|e| invalid(e.to_string()))?;
    py.import("json")?.call_method1("loads", (text,))
}

/// Writes a raster to a file.
///
/// Args:
///     raster: The raster.
///     path: The output path. Its extension tells the format unless `driver` is given.
///     driver: The format's short name, such as `"GTiff"`, `"COG"` or `"AAIGrid"`.
///     compress: GeoTIFF/COG compression: `"NONE"`, `"LZW"`, `"DEFLATE"`, `"PACKBITS"`, `"JPEG"`
///         or `"WEBP"`.
///     tile_size: Write GeoTIFF tiles of this size.
///     bigtiff: Write a BigTIFF.
///     options: Format-specific creation options, as with `Raster.write(options=...)`.
#[pyfunction]
#[pyo3(signature = (raster, path, driver=None, compress=None, tile_size=None, bigtiff=false, options=None))]
#[allow(clippy::too_many_arguments)]
fn write_raster(
    py: Python<'_>,
    raster: &mut PyRaster,
    path: &str,
    driver: Option<&str>,
    compress: Option<String>,
    tile_size: Option<u32>,
    bigtiff: bool,
    options: Option<std::collections::BTreeMap<String, String>>,
) -> PyResult<()> {
    let creation_options = options;
    let options = crate::raster::write_options_with_creation(driver, compress, tile_size, bigtiff, creation_options)?;
    raster.write_with_options(py, path, options)
}

/// Writes rasters into one netCDF-4 file, each in its group.
///
/// Each raster goes in its group, with its own dimensions, coordinate variables and grid mapping,
/// as the netCDF library lays out groups. The rasters read back as
/// `NETCDF:"file.nc":/group/Band1`, in terrio and in GDAL.
///
/// Args:
///     rasters: `(group, raster)` pairs, or a dict from group to raster. A group is a path such as
///         `"/terrain/dem"` (groups are created as needed), or `"/"` for the root group.
///     path: The output netCDF file.
///     options: netCDF creation options, as GDAL names them: `FORMAT` (`NC4`, the default, which
///         groups need), `COMPRESS` (`DEFLATE`), `ZLEVEL` and `CHUNKING`.
///
/// Raises:
///     InvalidArgumentError: If there are no rasters, or two of them are in the same group.
#[pyfunction]
#[pyo3(signature = (rasters, path, options=None))]
fn write_netcdf_groups(
    py: Python<'_>,
    rasters: &Bound<'_, PyAny>,
    path: &str,
    options: Option<std::collections::BTreeMap<String, String>>,
) -> PyResult<()> {
    let o = terrio::RasterWriteOptions { creation_options: crate::raster::validated_creation_options(options)?, ..Default::default() };
    let pairs: Vec<(String, Bound<'_, PyAny>)> = match rasters.cast::<pyo3::types::PyDict>() {
        Ok(d) => d.iter().map(|(k, v)| Ok((k.extract::<String>()?, v))).collect::<PyResult<_>>()?,
        Err(_) => rasters.try_iter()?.map(|item| item?.extract::<(String, Bound<'_, PyAny>)>()).collect::<PyResult<_>>()?,
    };
    let mut datasets: Vec<(String, terrio::RasterDataset)> = Vec::with_capacity(pairs.len());
    for (group, r) in pairs {
        let mut raster = r.extract::<PyRefMut<'_, PyRaster>>()?;
        let ds = raster.with_dataset(|ds| Ok(ds.clone())).py()?;
        datasets.push((group, ds));
    }
    let refs: Vec<(&str, &terrio::RasterDataset)> = datasets.iter().map(|(g, ds)| (g.as_str(), ds)).collect();
    crate::with_warnings(py, || terrio::write_netcdf_groups(&refs, path, &o))
}

/// Writes vector data to a file.
///
/// Args:
///     data: A `Layer`, a `VectorDataset`, a list of layers, or GeoJSON: a dict, a JSON string,
///         or any object with `__geo_interface__` (such as a GeoDataFrame), or Arrow data (such as
///         a pyarrow Table). GeoParquet output keeps the column types of a GeoDataFrame and of
///         Arrow data; the others, and an append, hold the types of a `Layer`'s fields.
///     path: The output path. Its extension tells the format unless `driver` is given.
///     driver: The format's short name, such as `"GPKG"`, `"FlatGeobuf"` or `"ESRI Shapefile"`.
///     layer_name: The layer name for GeoJSON and Arrow input. By default, the output file's stem.
///     crs: The CRS of GeoJSON and Arrow input. By default, that of a GeoDataFrame or of the
///         GeoArrow metadata, otherwise EPSG:4326 for GeoJSON.
///     append: Add the features to the layers of an existing output.
///     overwrite: Replace the layers of the same name in an existing output.
///     preserve_declared_geometry_type: GPKG: retain the declared base geometry type, including Unknown.
///     preserve_fid: GPKG: use feature IDs as primary keys. Conflicting keys raise an error.
///     cityjson_version: CityJSON output: "1.1" or "2.0" (the default).
///     citygml_version: CityGML output: "2.0" or "3.0" (the default).
///     citygml_lod0_surface: CityGML 2.0 LoD 0 fallback: "footprint" or "roof-edge".
///     options: Layer creation options, as GDAL names them and `terrio convert --lco` takes them
///         (a mapping), such as CSV `{"GEOMETRY": "AS_XY", "SEPARATOR": "SEMICOLON"}`, GeoJSON
///         `RFC7946`, XLSX `HEADER_STYLE`, GeoParquet `COMPRESSION` or vector tile `MAXZOOM`.
///
/// Raises:
///     InvalidArgumentError: If several layers go to a single-layer format, or no writer of
///         the output takes an option (outputs other than XLSX and vector tiles take the CSV
///         and GeoJSON names, each for its own format).
#[pyfunction]
#[pyo3(signature = (data, path, driver=None, layer_name=None, crs=None, append=false, overwrite=false, *, preserve_declared_geometry_type=false, preserve_fid=false, cityjson_version=None, citygml_version=None, citygml_lod0_surface=None, options=None))]
#[allow(clippy::too_many_arguments)]
fn write_vector(
    py: Python<'_>,
    data: &Bound<'_, PyAny>,
    path: &str,
    driver: Option<&str>,
    layer_name: Option<&str>,
    crs: Option<&str>,
    append: bool,
    overwrite: bool,
    preserve_declared_geometry_type: bool,
    preserve_fid: bool,
    cityjson_version: Option<&str>,
    citygml_version: Option<&str>,
    citygml_lod0_surface: Option<&str>,
    options: Option<std::collections::BTreeMap<String, String>>,
) -> PyResult<()> {
    let stem = std::path::Path::new(path).file_stem().and_then(|s| s.to_str()).unwrap_or("layer").to_string();
    // A layer, or a dataset of one layer, is written where it is, as a copy of a large one would
    // double its memory; lists of layers and other data are converted (copied) first.
    let held = match data.cast::<PyLayer>() {
        Ok(l) => Some(l.clone().unbind()),
        Err(_) => data.cast::<PyVectorDataset>().ok().and_then(|ds| ds.borrow().sole_layer(py)),
    };
    let layer = held.as_ref().map(|l| l.borrow(py));
    let resolved = layer.as_ref().map(|l| l.resolved());
    let mut options = layer_write_options(driver, path, options)?;
    options.preserve_declared_geometry_type = preserve_declared_geometry_type;
    options.preserve_fid = preserve_fid;
    options.cityjson_version = parse_cityjson_version(cityjson_version)?;
    options.citygml_version = parse_citygml_version(citygml_version)?;
    options.citygml_lod0_surface = parse_citygml_lod0_surface(citygml_lod0_surface)?;
    let mode = write_mode(append, overwrite)?;
    let name = Some(layer_name.unwrap_or(&stem));
    let mut layers = Vec::new();
    if resolved.is_none() {
        // GeoParquet holds Arrow data with its types, of which a layer has not all.
        let parquet = options.driver.or_else(|| VectorDriver::for_extension(path)) == Some(VectorDriver::Parquet);
        layers = match if parquet { arrow_data(data, crs)? } else { None } {
            None => layers_from_object(data, name, crs)?,
            Some((table, own)) => {
                let (schema, batches) = crate::arrow::batches_from_object(&table)?;
                let own = own.as_deref().map(SpatialRef::parse_literal).transpose().py()?;
                let write = || terrio::arrow::write_geoparquet(&schema, &batches, path, own.as_ref(), &options, mode);
                if crate::with_warnings(py, write)? {
                    return Ok(());
                }
                // Arrow data may be a stream, read once.
                if table.is(data) {
                    vec![crate::arrow::layer_from_batches(py, &schema, &batches, name, own.as_ref())?]
                } else {
                    layers_from_object(data, name, crs)?
                }
            }
        };
    }
    let to_write = match &resolved {
        Some(layer) => std::slice::from_ref(&**layer),
        None => &layers,
    };
    let _ = terrio::warnings::take();
    let written = py.detach_result(|| terrio::ops::vector_filter::write_vector_with_mode(to_write, path, &options, mode)).py();
    // The layer is released before the warnings are issued: a handler may change it.
    drop(resolved);
    drop(layer);
    let warned = crate::issue_warnings(py, terrio::warnings::take());
    written.and(warned)
}

/// Converts a dataset to another format, optionally reprojecting, subsetting and filtering it,
/// like `terrio convert`.
///
/// Args:
///     src: The input dataset's path or URL.
///     dst: The output path.
///     format: The output format's short name (`"GTiff"`, `"COG"`, `"GPKG"`,
///         `"ESRI Shapefile"`...). By default, chosen from the output's extension.
///     layers: Only these layers of a vector dataset.
///     t_srs: Reproject into this CRS (rasters are warped with nearest neighbour; see `warp`,
///         which applies a dataset mask: `convert` refuses a masked raster).
///     compress: GeoTIFF/COG compression.
///     tile_size: GeoTIFF/COG tile size.
///     bigtiff: Write a BigTIFF.
///     srcwin: Convert only this raster window, `(col_off, row_off, width, height)`.
///     overview: Convert this raster overview (0 is the largest) instead of the full
///         resolution.
///     where: Keep the features matching this OGR SQL expression.
///     spat: Keep the features intersecting this rectangle `(min_x, min_y, max_x, max_y)`.
///     spat_srs: The CRS of `spat`. By default, that of the layer.
///     select: Keep only these fields, in this order.
///     limit: Keep at most this many features per layer.
///     sql: Read the documented SQL subset, including expressions, DISTINCT, grouped summaries,
///         LEFT JOIN and spatial functions.
///     nln: The output layer name.
///     nlt: Convert geometries: `"PROMOTE_TO_MULTI"`, `"POINT"`, `"MULTIPOLYGON"`...;
///         `"NONE"` drops them, and a streamed conversion of GeoParquet (no `sql`) then
///         leaves its geometry column unread unless `spat`, `explodecollections`, `simplify`
///         or `segmentize` needs it.
///     explodecollections: Write each part of multi-part geometries as its own feature.
///     simplify: Simplify geometries with this tolerance, preserving topology, before
///         reprojection (`ogr2ogr -simplify`).
///     segmentize: Add vertices so that no segment is longer than this, before reprojection
///         (`ogr2ogr -segmentize`).
///     s_srs: The CRS of the input, overriding what it declares.
///     a_srs: Assign this CRS to the output, without reprojecting.
///     append: Add the features to the layers of an existing output.
///     overwrite: Replace the layers of the same name in an existing output.
///     preserve_fid: GPKG: use feature IDs as primary keys. Conflicting keys raise an error.
///     options: Creation options, as GDAL names them (a mapping or `(key, value)` pairs): for a
///         raster, raster creation options (`terrio convert --co`), such as COG
///         `OVERVIEW_RESAMPLING`, `RESAMPLING` and `OVERVIEW_COUNT`; for a vector dataset, layer
///         creation options (`terrio convert --lco`), such as CSV `GEOMETRY` and `SEPARATOR`.
///         A COG written from a GeoTIFF with overviews copies them as GDAL's COG driver does
///         (`OVERVIEWS` `AUTO`, the default, or `FORCE_USE_EXISTING`), at their sizes and with
///         their pixels and masks; `IGNORE_EXISTING` computes new ones and `NONE` writes none,
///         and `OVERVIEW_COUNT` keeps the first levels of the source's. Copied overviews take
///         no resampling.
///     cityjson_version: CityJSON output: "1.1" or "2.0" (the default).
///     citygml_version: CityGML output: "2.0" or "3.0" (the default).
///     citygml_lod0_surface: CityGML 2.0 LoD 0 fallback: "footprint" or "roof-edge".
///     overview_resampling: The resampling of the COG overviews it computes (`"cubic"`, the default, as GDAL's
///         COG driver; `"nearest"`, `"average"`, `"rms"`, `"bilinear"`, `"cubicspline"`,
///         `"lanczos"`, `"mode"`; terrio's `"area_matched"` and `"area_matched_mode"`, which keep
///         the valid area of a raster with nodata).
///
/// Raises:
///     InvalidArgumentError: If an option does not apply to the input.
#[pyfunction]
#[pyo3(signature = (
    src, dst, *, format=None, layers=None, t_srs=None, compress=None, tile_size=None, bigtiff=false, srcwin=None,
    overview=None, r#where=None, spat=None, spat_srs=None, select=None, limit=None, sql=None, nln=None, nlt=None,
    explodecollections=false, simplify=None, segmentize=None, s_srs=None, a_srs=None, append=false, overwrite=false,
    options=None, overview_resampling=None, ct_opt=None, cityjson_version=None, citygml_version=None, citygml_lod0_surface=None,
    preserve_fid=false
))]
#[allow(clippy::too_many_arguments)]
fn convert(
    py: Python<'_>,
    src: &str,
    dst: &str,
    format: Option<&str>,
    layers: Option<Vec<String>>,
    t_srs: Option<&str>,
    compress: Option<String>,
    tile_size: Option<u32>,
    bigtiff: bool,
    srcwin: Option<&Bound<'_, PyAny>>,
    overview: Option<usize>,
    r#where: Option<String>,
    spat: Option<(f64, f64, f64, f64)>,
    spat_srs: Option<&str>,
    select: Option<Vec<String>>,
    limit: Option<usize>,
    sql: Option<String>,
    nln: Option<String>,
    nlt: Option<&str>,
    explodecollections: bool,
    simplify: Option<f64>,
    segmentize: Option<f64>,
    s_srs: Option<&str>,
    a_srs: Option<&str>,
    append: bool,
    overwrite: bool,
    options: Option<Bound<'_, PyAny>>,
    overview_resampling: Option<String>,
    ct_opt: Option<std::collections::HashMap<String, String>>,
    cityjson_version: Option<&str>,
    citygml_version: Option<&str>,
    citygml_lod0_surface: Option<&str>,
    preserve_fid: bool,
) -> PyResult<()> {
    use terrio::ops::vector_geom::GeometryOp;
    if preserve_fid && format.map_or_else(|| VectorDriver::for_extension(dst), VectorDriver::from_name) != Some(VectorDriver::GPKG) {
        return Err(invalid("preserve_fid applies to GPKG output"));
    }
    if (citygml_version.is_some() || citygml_lod0_surface.is_some())
        && format.map_or_else(|| VectorDriver::for_extension(dst), VectorDriver::from_name) != Some(VectorDriver::CityGML)
    {
        return Err(invalid("citygml_version/citygml_lod0_surface applies to CityGML output"));
    }
    if cityjson_version.is_some()
        && format.map_or_else(|| VectorDriver::for_extension(dst), VectorDriver::from_name) != Some(VectorDriver::CityJSON)
    {
        return Err(invalid("cityjson_version applies to CityJSON output"));
    }
    if simplify.is_some() && segmentize.is_some() {
        return Err(invalid("simplify and segmentize cannot be combined"));
    }
    let srcwin = srcwin.map(|w| crate::raster::parse_window(w, "srcwin")).transpose()?;
    // As ogr2ogr, values that are not positive leave the geometries unchanged.
    let geometry_op = GeometryOp::from_ogr2ogr(simplify, segmentize);
    let transform_options = TransformOptions::from_strict_options(&ct_opt.unwrap_or_default().into_iter().collect::<Vec<_>>()).py()?;
    let t_srs = srs(t_srs)?;
    let creation_options = options.as_ref().map(crate::raster::string_pairs).transpose()?.unwrap_or_default();
    let vector_options = VectorTranslateOptions {
        where_clause: r#where,
        sql,
        spatial_filter: spat,
        spatial_filter_srs: srs(spat_srs)?,
        select,
        limit,
        layer_name: nln,
        geometry_type: nlt.map(GeometryConversion::parse).transpose().py()?,
        explode_collections: explodecollections,
        clip: None,
        join: None,
        geometry_op,
        strict_geometry_op: false,
        src_srs: srs(s_srs)?,
        dst_srs: t_srs.clone(),
        assign_srs: srs(a_srs)?,
        transform_options: transform_options.clone(),
    };
    let vector_set = vector_options.where_clause.is_some()
        || vector_options.sql.is_some()
        || vector_options.spatial_filter.is_some()
        || vector_options.select.is_some()
        || vector_options.limit.is_some()
        || vector_options.layer_name.is_some()
        || vector_options.geometry_type.is_some()
        || vector_options.explode_collections
        || simplify.is_some()
        || segmentize.is_some()
        || vector_options.src_srs.is_some()
        || vector_options.assign_srs.is_some()
        || append
        || overwrite
        || preserve_fid
        || cityjson_version.is_some()
        || citygml_version.is_some()
        || citygml_lod0_surface.is_some();
    let mode = write_mode(append, overwrite)?;
    let raster_options = match format.map(terrio::formats::RasterDriver::from_name) {
        Some(None) => None,
        _ => {
            let mut o = write_options(format, compress, tile_size, bigtiff)?;
            o.creation_options = creation_options.clone();
            o.overview_resampling = overview_resampling;
            Some(o)
        }
    };
    let vector_write = match format.map(VectorDriver::from_name) {
        Some(None) => None,
        _ => {
            let mut options = vector_write_options(format)?;
            options.preserve_fid = preserve_fid;
            options.cityjson_version = parse_cityjson_version(cityjson_version)?;
            options.citygml_version = parse_citygml_version(citygml_version)?;
            options.citygml_lod0_surface = parse_citygml_lod0_surface(citygml_lod0_surface)?;
            Some(options)
        }
    };
    // The layer creation options, set when the input is a vector dataset.
    let layer_options = |o: &mut VectorWriteOptions| o.set_creation_options(dst, creation_options.iter().map(|(k, v)| (k, v)));
    // An output only a vector dataset can be written to refuses its options before the input is
    // read, whatever the input (a raster cannot be written there either). Outputs a raster can be
    // written to as well check them once the input turns out to be a vector dataset, so a raster
    // input to those reports its own errors.
    if VectorDriver::is_vector_only_output(format, dst)
        && let Some(o) = &vector_write
    {
        layer_options(&mut o.clone()).py()?;
    }
    crate::with_warnings(py, || -> terrio::Result<()> {
        // Vector conversions between formats read and written as streams go a chunk of
        // features at a time, in bounded memory. Options a vector output refuses are reported
        // when the input is read whole, below.
        let mut stream_write = vector_write.clone().unwrap_or_default();
        if srcwin.is_none()
            && overview.is_none()
            && mode != WriteMode::Append
            && !terrio::tiles::is_archive(src)
            && layer_options(&mut stream_write).is_ok()
        {
            let stream = terrio::stream::ConvertOptions {
                open: VectorOpenOptions {
                    layers: layers.clone().unwrap_or_default(),
                    spatial_filter: vector_options.read_filter(src),
                    ..Default::default()
                },
                translate: vector_options.clone(),
                write: stream_write,
                mode,
                ..Default::default()
            };
            if vector_write.is_some() && terrio::stream::can_convert_stream(src, dst, &stream) {
                return terrio::stream::convert(src, dst, &stream);
            }
        }
        use terrio::formats::RasterDriver as D;
        let plain_raster =
            srcwin.is_none() && overview.is_none() && t_srs.is_none() && !vector_set && layers.is_none() && !terrio::tiles::is_archive(src);
        let output = raster_options.as_ref().and_then(|o| o.driver.or_else(|| D::for_extension(dst)));
        // A raster written as a tile archive is read by window and tiled a tile row at a time.
        if plain_raster
            && terrio::tiles::is_archive(dst)
            && let Some(options) = &raster_options
            && matches!(output, Some(D::PMTiles | D::MBTiles))
            && let Ok(mut r) = terrio::open_raster_lazy(src)
        {
            return r.write(dst, options);
        }
        // As the CLI's convert: only a GeoTIFF or a COG keeps the dataset mask of a source, so any other
        // raster format refuses a masked one, whichever path below writes it.
        if plain_raster
            && output.is_some_and(|d| !matches!(d, D::GTiff | D::Cog))
            && terrio::open_raster_lazy(src).is_ok_and(|r| r.has_mask())
        {
            return Err(terrio::Error::InvalidArgument("this output format does not preserve dataset masks; write GeoTIFF or COG".into()));
        }
        // A raster written as a GeoTIFF, a COG or a Zarr store (its overviews each from the level
        // above) is read and written a strip of rows at a time, as the CLI's convert does.
        if plain_raster
            && let Some(options) = &raster_options
            && matches!(output, Some(D::GTiff | D::Cog | D::Zarr))
            && let Some(mut r) = terrio::open_raster_by_window(src)
        {
            let mut options = options.clone();
            r.keep_unreferenced(&mut options, dst);
            return r.write(dst, &options);
        }
        // The source's mask, read with the pixels: `open` and `read_window` return pixels only.
        let mut source_mask = None;
        let ds = if srcwin.is_some() || overview.is_some() {
            let mut r = terrio::open_raster_lazy(src)?;
            let (lw, lh) = match overview {
                Some(i) => r.overviews().get(i).copied().ok_or_else(|| {
                    terrio::Error::InvalidArgument(format!("no overview {i}: the raster has {} overview(s)", r.overviews().len()))
                })?,
                None => (r.width(), r.height()),
            };
            let window = match srcwin.as_ref() {
                Some(w) => w.resolve_window(lw, lh)?,
                None => Window::full(lw, lh),
            };
            source_mask = r.read_mask(window, overview)?;
            Dataset::Raster(r.read_window(window, &WindowOptions { bands: Vec::new(), overview })?)
        } else {
            // Readers with a spatial index skip the features outside the `spat` rectangle.
            let spatial_filter = vector_options.read_filter(src);
            match layers {
                Some(layers) => {
                    Dataset::Vector(terrio::open_vector(src, &VectorOpenOptions { layers, spatial_filter, ..Default::default() })?)
                }
                None if spatial_filter.is_some() => {
                    Dataset::Vector(terrio::open_vector(src, &VectorOpenOptions { spatial_filter, ..Default::default() })?)
                }
                None => terrio::open(src)?,
            }
        };
        match ds {
            Dataset::Raster(r) => {
                if vector_set {
                    return Err(terrio::Error::InvalidArgument("the vector options apply to vector inputs only".into()));
                }
                let options = raster_options
                    .ok_or_else(|| terrio::Error::InvalidArgument(format!("unknown raster format '{}'", format.unwrap_or_default())))?;
                let mut r = r;
                let mut options = options;
                // As the CLI's convert: only a GeoTIFF or a COG keeps a mask, and a reprojection drops it.
                let masked = source_mask.is_some() || (t_srs.is_some() && terrio::open_raster_lazy(src).is_ok_and(|s| s.has_mask()));
                if masked && t_srs.is_some() {
                    return Err(terrio::Error::InvalidArgument(
                        "reprojection does not preserve dataset masks; use `terrio warp`, which applies them".into(),
                    ));
                }
                if masked && !matches!(output, Some(D::GTiff | D::Cog)) {
                    return Err(terrio::Error::InvalidArgument(
                        "this output format does not preserve dataset masks; write GeoTIFF or COG".into(),
                    ));
                }
                options.mask = source_mask;
                if let Some(dst_srs) = t_srs {
                    let o = terrio::ops::warp::WarpOptions {
                        dst_srs: Some(dst_srs),
                        transform_options: transform_options.clone(),
                        ..Default::default()
                    };
                    r = terrio::ops::warp::warp(&[&r], &o)?;
                } else {
                    // A source without a geotransform gives an output without one, as the CLI's.
                    r.keep_unreferenced(&mut options, dst);
                    if srcwin.is_none() && overview.is_none() {
                        // GDAL computes COG overviews in blocks of the source's (square) blocks.
                        options.source_block_size = terrio::LazyRaster::open_tiff(src).ok().flatten().and_then(|t| t.block_size());
                    }
                }
                options.keep_source_mask(dst, &[src]);
                terrio::write_raster_dataset(&r, dst, &options)
            }
            Dataset::Vector(v) => {
                let mut options = vector_write
                    .ok_or_else(|| terrio::Error::InvalidArgument(format!("unknown vector format '{}'", format.unwrap_or_default())))?;
                layer_options(&mut options)?;
                // A KML or KMZ output holds the shared styles; elsewhere each feature gets its style.
                let output = options.driver.or_else(|| VectorDriver::for_extension(dst));
                let layers = if output.is_some_and(|d| d.holds_style_table()) {
                    options.style_table = v.style_table;
                    terrio::ops::vector_filter::translate_owned(v.layers, &vector_options)?
                } else {
                    let (layers, list_types) = terrio::stream::translate_dataset(v, &vector_options)?;
                    options.parquet.list_types = list_types;
                    layers
                };
                terrio::ops::vector_filter::write_vector_with_mode(&layers, dst, &options, mode)
            }
        }
    })
}

/// Opens the layers given to an operation: a path, or layers in memory.
pub(crate) fn input_layers(py: Python<'_>, src: &Bound<'_, PyAny>, layers: Option<Vec<String>>) -> PyResult<Vec<terrio::Layer>> {
    match crate::vector::vector_path(src)? {
        Some(path) => {
            let options = VectorOpenOptions { layers: layers.unwrap_or_default(), ..Default::default() };
            Ok(py.detach_result(|| terrio::open_vector(&path, &options)).py()?.into_resolved_layers())
        }
        None => {
            let all = layers_from_object(src, None, None)?;
            Ok(match layers {
                Some(names) => terrio::ops::vector_filter::select_layers(all, &names).py()?,
                None => all,
            })
        }
    }
}

/// Runs a read-only OGR SQL subset query on vector layers.
///
/// Args:
///     src: Vector data: a path, a `Layer`, a GeoDataFrame, GeoJSON, WKT, Shapely geometries...
///         (see "Vector inputs" in the Python guide).
///     query: SELECT statement, including computed columns, DISTINCT, grouped summaries,
///         LEFT JOIN or the documented spatial functions.
///     layers: Restrict the available input layers.
///     nlt: Convert the result's geometries, as `ogr2ogr -sql ... -nlt` does: `"NONE"` drops
///         them (a single-layer query of a GeoParquet path then leaves its geometry column
///         unread unless it uses it; joins and WHERE clauses with spatial functions read the
///         layer whole), `"PROMOTE_TO_MULTI"`, `"POINT"`, `"MULTIPOLYGON"`...
///
/// Returns:
///     Layer: The query result. As in GDAL's OGR SQL, it keeps the geometry without the query
///     naming it; DISTINCT, GROUP BY and summaries discard geometry. Spatial geometry
///     expressions replace the primary geometry; see docs/sql.md for scope.
#[pyfunction]
#[pyo3(signature = (src, query, *, layers=None, nlt=None))]
fn sql(py: Python<'_>, src: &Bound<'_, PyAny>, query: &str, layers: Option<Vec<String>>, nlt: Option<&str>) -> PyResult<PyLayer> {
    let geometry_type = nlt.map(GeometryConversion::parse).transpose().py()?;
    // A path passes the query's WHERE clause to its reader (GeoParquet row-group pruning, a
    // GeoPackage on disk streamed with its geometries decoded for matching rows only).
    if let Some(path) = crate::vector::vector_path(src)? {
        let options = VectorOpenOptions { layers: layers.unwrap_or_default(), ..Default::default() };
        return Ok(PyLayer::from(py.detach_result(|| terrio::ops::sql::query_path_with(&path, query, &options, geometry_type)).py()?));
    }
    let inputs = input_layers(py, src, layers)?;
    let inner = py.detach_result(|| terrio::ops::sql::query_with(&inputs, query, geometry_type)).py()?;
    Ok(PyLayer::from(inner))
}

/// A raster path as UTF-8, accepting Python strings and os.PathLike objects.
/// Rasters return None so they keep their existing in-memory/lazy handling.
pub(crate) fn raster_path(src: &Bound<'_, PyAny>) -> PyResult<Option<String>> {
    if src.cast::<PyRaster>().is_ok() {
        return Ok(None);
    }
    let path = src.extract::<std::path::PathBuf>().map_err(|_| invalid("expected a path or a terrio.Raster"))?;
    path.into_os_string().into_string().map(Some).map_err(|_| invalid("raster paths must be UTF-8"))
}

/// The stored resolution an operation reads from (`gdal_translate -ovr`, `gdalwarp -ovr`):
/// `"AUTO"` (the default), `"AUTO-n"`, `"NONE"` or a level from 0, as an int or a string.
pub(crate) fn overview_arg(v: Option<&Bound<'_, PyAny>>) -> PyResult<OverviewSelection> {
    match v {
        None => Ok(OverviewSelection::Auto),
        Some(v) if v.is_instance_of::<PyBool>() => Err(invalid("overview must not be a boolean")),
        Some(v) => match v.extract::<usize>() {
            Ok(level) => Ok(OverviewSelection::Level(level)),
            Err(_) => {
                OverviewSelection::parse(&v.extract::<String>().map_err(|_| invalid("overview is AUTO, AUTO-n, NONE or a level from 0"))?)
                    .py()
            }
        },
    }
}

/// Opens the raster given to an operation: a path, or a `Raster`. A raster in memory is shared,
/// not copied.
pub(crate) fn input_raster(py: Python<'_>, src: &Bound<'_, PyAny>) -> PyResult<Arc<RasterDataset>> {
    match raster_path(src)? {
        Some(path) => crate::with_warnings(py, || terrio::open_raster(&path)).map(Arc::new),
        None => {
            let mut r = src.cast::<PyRaster>().map_err(|_| invalid("expected a path or a terrio.Raster"))?.borrow_mut();
            match r.inner.shared_dataset() {
                Some(ds) => Ok(ds),
                None => r.inner.read().map(Arc::new).py(),
            }
        }
    }
}

/// Burns vector geometries into a raster, like `terrio rasterize` (GDAL's `gdal_rasterize`).
///
/// Args:
///     src: The vector data: a path, a `Layer`, a GeoDataFrame, GeoJSON, WKT, Shapely
///         geometries... (see "Vector inputs" in the Python guide).
///     dst: Also write the raster to this path.
///     layers: The layers to burn, by name. Needed when the dataset has several.
///     sql: Burn the result of `SELECT fields FROM layer [WHERE ...]` instead of whole layers.
///     burn: The value to burn (a number, or one per output band).
///     attribute: Burn the values of this attribute field instead.
///     where: Only burn the features matching this OGR SQL expression.
///     tr: The pixel size `(xres, yres)`.
///     ts: The size in pixels `(width, height)`; one may be 0 to keep the aspect ratio.
///     te: The extent `(min_x, min_y, max_x, max_y)`. By default, that of the layers.
///     tap: Align the extent on multiples of the pixel size.
///     like: Use the grid of this raster (a path or a `Raster`).
///     background: Copy this raster's pixels and metadata before burning (a path or a `Raster`).
///         Use add=True with signed attributes to raise or lower elevations. Cannot be combined
///         with like, tr, ts, te, tap, ot, init, nodata or a_srs. Edits all bands. Separate
///         validity masks are not copied; nodata masks follow the edited values.
///         With add=True, covered nodata samples also receive offsets: -9999 plus -2.5
///         becomes -10001.5 and is marked valid. NaN remains NaN. Check voids before adding offsets.
///         Burn and add values use stored sample units. Band scale/offset are retained, not applied.
///     ot: The output data type: `"Byte"`, `"Int16"`, `"UInt16"`, `"Int32"`, `"Float32"`,
///         `"Float64"` (the default)...
///     init: The initial pixel values (a number, or one per band). Defaults to nodata when set,
///         otherwise 0, for all output formats and in-memory rasters.
///     nodata: The output nodata value.
///     all_touched: Burn every pixel touched by lines or polygons, not only those whose centre is
///         inside.
///     add: Add the burn values to the pixels instead of replacing them.
///     a_srs: The output CRS. Geometries are taken to be in it, without reprojecting.
///     format: The output format's short name, for `dst`.
///     compress: GeoTIFF/COG compression, for `dst`.
///     tile_size: GeoTIFF/COG tile size, for `dst`.
///     bigtiff: Write a BigTIFF, for `dst`.
///     options: Format-specific creation options, as with `Raster.write(options=...)`.
///
/// Returns:
///     Raster: The raster, in memory.
#[pyfunction]
#[pyo3(signature = (
    src, dst=None, *, layers=None, sql=None, burn=None, attribute=None, r#where=None, tr=None, ts=None, te=None,
    tap=false, like=None, ot=None, init=None, nodata=None, all_touched=false, add=false, a_srs=None, format=None,
    compress=None, tile_size=None, bigtiff=false, options=None, background=None
))]
#[allow(clippy::too_many_arguments)]
fn rasterize(
    py: Python<'_>,
    src: &Bound<'_, PyAny>,
    dst: Option<&str>,
    layers: Option<Vec<String>>,
    sql: Option<String>,
    burn: Option<&Bound<'_, PyAny>>,
    attribute: Option<String>,
    r#where: Option<String>,
    tr: Option<(f64, f64)>,
    ts: Option<(usize, usize)>,
    te: Option<(f64, f64, f64, f64)>,
    tap: bool,
    like: Option<&Bound<'_, PyAny>>,
    ot: Option<&str>,
    init: Option<&Bound<'_, PyAny>>,
    nodata: Option<f64>,
    all_touched: bool,
    add: bool,
    a_srs: Option<&str>,
    format: Option<&str>,
    compress: Option<String>,
    tile_size: Option<u32>,
    bigtiff: bool,
    options: Option<std::collections::BTreeMap<String, String>>,
    background: Option<&Bound<'_, PyAny>>,
) -> PyResult<PyRaster> {
    let creation_options = options;
    let numbers = |v: Option<&Bound<'_, PyAny>>| -> PyResult<Vec<f64>> {
        match v {
            None => Ok(Vec::new()),
            Some(v) => match v.extract::<f64>() {
                Ok(x) => Ok(vec![x]),
                Err(_) => v.extract::<Vec<f64>>(),
            },
        }
    };
    let burn_values = numbers(burn)?;
    if burn_values.is_empty() && attribute.is_none() {
        return Err(invalid("give burn or attribute"));
    }
    let named_layers = layers.is_some();
    let all = input_layers(py, src, layers)?;
    let to_burn = match &sql {
        Some(sql) => {
            let o = VectorTranslateOptions { sql: Some(sql.clone()), ..Default::default() };
            py.detach_result(|| terrio::ops::vector_filter::translate(&all, &o)).py()?
        }
        None if !named_layers && all.len() != 1 => {
            let names: Vec<&str> = all.iter().map(|l| l.name.as_str()).collect();
            return Err(invalid(format!("the dataset has {} layers: choose with layers or sql ({})", all.len(), names.join(", "))));
        }
        None => all,
    };
    let grid = like.map(|l| input_raster(py, l)).transpose()?.map(|r| Grid::like(&r));
    let background = background.map(|r| input_raster(py, r)).transpose()?;
    let options = RasterizeOptions {
        burn_values,
        attribute,
        where_clause: r#where,
        resolution: tr,
        size: ts,
        extent: te,
        target_aligned: tap,
        grid,
        data_type: ot.map(data_type).transpose()?,
        init: numbers(init)?,
        nodata,
        all_touched,
        merge: if add { MergeAlg::Add } else { MergeAlg::Replace },
        assign_srs: srs(a_srs)?,
    };
    let write =
        dst.map(|_| crate::raster::write_options_with_creation(format, compress, tile_size, bigtiff, creation_options)).transpose()?;
    let out = crate::with_warnings(py, || -> terrio::Result<RasterDataset> {
        let out = match &background {
            Some(raster) => terrio::ops::rasterize::rasterize_on(raster, &to_burn, &options)?,
            None => terrio::ops::rasterize::rasterize(&to_burn, &options)?,
        };
        if let (Some(path), Some(o)) = (dst, &write) {
            terrio::write_raster_dataset(&out, path, o)?;
        }
        Ok(out)
    })?;
    Ok(PyRaster::from_dataset(out))
}

/// Turns a raster band into polygons of connected pixels with the same value, like
/// `terrio polygonize` (GDAL's `gdal_polygonize`).
///
/// Args:
///     src: The raster: a path or a `Raster`.
///     dst: Also write the polygons to this path.
///     band: The band to polygonize, numbered from 1.
///     field: The name of the field receiving the pixel values.
///     layer_name: The layer name. By default, the output file's stem, or `"polygonized"`.
///     connectedness: 4 to connect pixels through their sides only, 8 to connect them through
///         their corners too.
///     nomask: Do not leave out nodata pixels.
///     mask: Leave out the pixels where the first band of this raster (a path or a `Raster`) is 0.
///     format: The output format's short name, for `dst`.
///     append: Add the polygons to the layer of the same name in an existing output.
///     overwrite: Replace the layer of the same name in an existing output.
///
/// Returns:
///     Layer: The polygons, with the pixel value in `field`.
#[pyfunction]
#[pyo3(signature = (
    src, dst=None, *, band=1, field="DN", layer_name=None, connectedness=4, nomask=false, mask=None, format=None,
    append=false, overwrite=false
))]
#[allow(clippy::too_many_arguments)]
fn polygonize(
    py: Python<'_>,
    src: &Bound<'_, PyAny>,
    dst: Option<&str>,
    band: usize,
    field: &str,
    layer_name: Option<String>,
    connectedness: u8,
    nomask: bool,
    mask: Option<&Bound<'_, PyAny>>,
    format: Option<&str>,
    append: bool,
    overwrite: bool,
) -> PyResult<PyLayer> {
    if band == 0 {
        return Err(invalid("bands are numbered from 1"));
    }
    if connectedness != 4 && connectedness != 8 {
        return Err(invalid("connectedness is 4 or 8"));
    }
    let ds = input_raster(py, src)?;
    let mask = mask.map(|m| input_raster(py, m).map(Arc::unwrap_or_clone)).transpose()?;
    let stem = dst.and_then(|d| std::path::Path::new(d).file_stem()).and_then(|s| s.to_str()).unwrap_or("polygonized").to_string();
    let options = PolygonizeOptions {
        band: band - 1,
        field_name: field.to_string(),
        layer_name: layer_name.unwrap_or(stem),
        connectedness8: connectedness == 8,
        ignore_nodata: nomask,
        mask,
    };
    let write = dst.map(|_| vector_write_options(format)).transpose()?;
    let mode = write_mode(append, overwrite)?;
    let layer = py
        .detach_result(|| -> terrio::Result<terrio::Layer> {
            let layer = terrio::ops::polygonize::polygonize(&ds, &options)?;
            if let (Some(path), Some(o)) = (dst, &write) {
                terrio::ops::vector_filter::write_vector_with_mode(std::slice::from_ref(&layer), path, o, mode)?;
            }
            Ok(layer)
        })
        .py()?;
    Ok(PyLayer::from(layer))
}

/// Transform bounds through the shared CRS implementation, including interior poles.
///
/// Args:
///     src_crs: Source CRS definition.
///     dst_crs: Target CRS definition.
///     bounds: Source (left, bottom, right, top).
///     densify_pts: Interior points per edge.
///
/// Returns:
///     tuple: Target (left, bottom, right, top).
///
/// Raises:
///     CRSError: If the CRSs or bounds cannot be transformed.
#[pyfunction]
#[pyo3(signature = (src_crs, dst_crs, bounds, densify_pts=21))]
fn transform_bounds(
    py: Python<'_>,
    src_crs: &str,
    dst_crs: &str,
    bounds: (f64, f64, f64, f64),
    densify_pts: usize,
) -> PyResult<(f64, f64, f64, f64)> {
    let src = SpatialRef::parse_literal(src_crs).py()?;
    let dst = SpatialRef::parse_literal(dst_crs).py()?;
    crate::with_warnings(py, || Transformer::new(&src, &dst)?.transform_bounds_densified(bounds, densify_pts))
}

/// Transforms coordinates from one CRS to another.
///
/// Coordinates are in GIS order whatever the CRS's axis order: x (easting, longitude) first.
/// Datum shift grids and geoid models are used when they can be found, as GDAL uses them (see
/// :func:`set_grid_search_paths`). With heights, between CRSs that both have heights
/// (geographic 3D CRSs such as ``"EPSG:4979"`` and compound CRSs such as ``"EPSG:4326+5773"``),
/// heights go through the datum transformation and geoid models; otherwise they are kept, as
/// GDAL keeps them between 2D CRSs.
///
/// Args:
///     xs: The x coordinates (a sequence or a NumPy array).
///     ys: The y coordinates.
///     src_crs: The source CRS: `"EPSG:4326"`, `"EPSG:4326+5773"`, WKT or a PROJ string.
///     dst_crs: The target CRS.
///     zs: Heights, or Cartesian Z for geocentric CRSs. Supply all three ordinates
///         for geocentric transforms; the 2D call uses input Z=0 and drops output Z.
///     s_coord_epoch: The coordinate epoch of the source coordinates (a decimal year), for a
///         dynamic source CRS (GDAL's ``-s_coord_epoch``).
///     t_coord_epoch: The coordinate epoch of the target coordinates, for a dynamic target CRS
///         (GDAL's ``-t_coord_epoch``).
///     promote_to_3d: Take the heights of 2D CRSs as ellipsoidal heights, so that datum
///         transformations change them, as GDAL does after ``PromoteTo3D``.
///     errcheck: Raise on a failed point (default True). If False, set every output
///         ordinate of that point to positive infinity and continue with the same
///         transformer. Invalid CRS definitions and array lengths still raise.
///
/// Returns:
///     tuple[numpy.ndarray, ...]: The transformed x and y coordinates, and heights when ``zs`` is
///     given, as float64.
///
/// Raises:
///     CRSError: If a CRS cannot be parsed or a point cannot be transformed
///         (:class:`terrio.errors.TransformDomainError` for a point outside the domain).
#[pyfunction]
#[pyo3(signature = (xs, ys, src_crs, dst_crs, zs=None, *, s_coord_epoch=None, t_coord_epoch=None, allow_ballpark=None, only_best=false, promote_to_3d=false, errcheck=true))]
#[allow(clippy::too_many_arguments)]
fn transform_points<'py>(
    py: Python<'py>,
    xs: &Bound<'py, PyAny>,
    ys: &Bound<'py, PyAny>,
    src_crs: &str,
    dst_crs: &str,
    zs: Option<&Bound<'py, PyAny>>,
    s_coord_epoch: Option<f64>,
    t_coord_epoch: Option<f64>,
    allow_ballpark: Option<bool>,
    only_best: bool,
    promote_to_3d: bool,
    errcheck: bool,
) -> PyResult<Bound<'py, PyTuple>> {
    let np = py.import("numpy")?;
    let coords = |v: &Bound<'py, PyAny>| -> PyResult<Vec<f64>> {
        let a = np.call_method1("ascontiguousarray", (v, "float64"))?.call_method0("ravel")?;
        Ok(a.cast_into::<PyArray1<f64>>()?.readonly().as_slice()?.to_vec())
    };
    let (xs, ys) = (coords(xs)?, coords(ys)?);
    if xs.len() != ys.len() {
        return Err(invalid(format!("xs and ys differ in length ({} and {})", xs.len(), ys.len())));
    }
    let zs = zs.map(coords).transpose()?;
    if let Some(z) = &zs
        && z.len() != xs.len()
    {
        return Err(invalid(format!("xs and zs differ in length ({} and {})", xs.len(), z.len())));
    }
    let src = SpatialRef::parse_literal(src_crs).py()?;
    let dst = SpatialRef::parse_literal(dst_crs).py()?;
    let opts = TransformOptions {
        source_coordinate_epoch: s_coord_epoch,
        target_coordinate_epoch: t_coord_epoch,
        allow_ballpark,
        only_best,
        promote_to_3d,
    };
    // A point outside the domain is an ordinary failure of the call, so that `with_warnings` prefers
    // it to a warning turned into an error, raised as the subclass callers tell it by.
    let mut outside = None;
    let transformed = crate::with_warnings(py, || -> terrio::Result<(Vec<f64>, Vec<f64>, Vec<f64>)> {
        let t = Transformer::with_options(&src, &dst, &opts)?;
        let mut ox = Vec::with_capacity(xs.len());
        let mut oy = Vec::with_capacity(ys.len());
        let mut oz = Vec::with_capacity(zs.as_ref().map_or(0, Vec::len));
        for (i, (x, y)) in xs.iter().zip(&ys).enumerate() {
            let result = match &zs {
                Some(z) => t.transform_3d_domain(*x, *y, z[i]),
                None => t.transform_domain(*x, *y).map(|opt| opt.map(|(a, b)| (a, b, 0.0))),
            };
            let (a, b, c) = match result {
                Ok(Some(point)) => point,
                Ok(None) if errcheck => {
                    // The error the checked transform gives for the point.
                    let error = match &zs {
                        Some(z) => t.transform_3d(*x, *y, z[i]).err(),
                        None => t.transform(*x, *y).err(),
                    }
                    .unwrap_or_else(|| terrio::Error::Crs(format!("cannot transform ({x}, {y})")));
                    outside = Some(error.to_string());
                    return Err(error);
                }
                Err(error) if errcheck => return Err(error),
                Ok(None) | Err(_) => (f64::INFINITY, f64::INFINITY, f64::INFINITY),
            };
            ox.push(a);
            oy.push(b);
            if zs.is_some() {
                oz.push(c);
            }
        }
        Ok((ox, oy, oz))
    });
    let (ox, oy, oz) = match (transformed, outside) {
        (Err(_), Some(message)) => {
            let cls = py.import("terrio.errors")?.getattr("TransformDomainError")?.cast_into::<pyo3::types::PyType>()?;
            return Err(PyErr::from_type(cls, message));
        }
        (transformed, _) => transformed?,
    };
    let (ox, oy) = (PyArray1::from_vec(py, ox), PyArray1::from_vec(py, oy));
    if zs.is_some() { PyTuple::new(py, [ox, oy, PyArray1::from_vec(py, oz)]) } else { PyTuple::new(py, [ox, oy]) }
}

/// Sets the directories datum shift and geoid grids are looked up in, instead of those of the
/// environment (``TERRIO_GRID_DIR``, ``PROJ_DATA``, ``PROJ_LIB``, PROJ's user directory and
/// terrio's download cache), as PROJ's ``proj_context_set_search_paths``.
///
/// While search paths are set, grids are read only from them, from registered grids and, with the
/// network on, from the PROJ CDN: a grid
/// named by a path in a CRS definition (``+nadgrids=/data/a.gsb``, ``./a.gsb``) is treated as
/// missing, so a definition from untrusted input cannot read grid files from arbitrary paths.
///
/// Args:
///     paths: The directories, in search order; ``None`` goes back to the environment's.
#[pyfunction]
#[pyo3(signature = (paths))]
fn set_grid_search_paths(paths: Option<Vec<std::path::PathBuf>>) {
    terrio::crs::set_grid_search_paths(paths);
}

/// Confines grids to the effective search directories, preserving configured or host defaults.
///
/// Call before creating transformers for untrusted CRS definitions. Grids named by a path
/// are then refused with a warning. Registered grids and the network policy are unchanged.
/// Use ``set_grid_search_paths(None)`` to restore the environment's search policy.
#[pyfunction]
fn confine_grid_search_paths() {
    terrio::crs::confine_grid_search_paths();
}

/// Returns the default directories where datum shift and geoid grids are looked up when no
/// explicit search paths are set (`TERRIO_GRID_DIR`, `PROJ_DATA`, `PROJ_LIB`, PROJ's user
/// directory and terrio's download cache; empty in WebAssembly).
#[pyfunction]
fn default_grid_search_paths() -> Vec<std::ffi::OsString> {
    terrio::crs::default_grid_search_paths().into_iter().map(std::path::PathBuf::into_os_string).collect()
}

/// Resets cached grid lookup and decoded grid state so newly saved files in a search directory
/// are discovered by subsequent `Transformer` instances.
#[pyfunction]
fn reset_grid_cache() {
    terrio::crs::reset_grid_cache();
}

/// Registers a datum shift or geoid grid from memory, available even with confined search paths.
///
/// Args:
///     name: The grid name used in CRS definitions.
///     data: The encoded grid bytes (GeoTIFF, NTv2 or GTX).
#[pyfunction]
fn register_grid(name: &str, data: &[u8]) {
    terrio::crs::register_grid(name, data.to_vec());
}

/// Enables or disables downloading grids from the PROJ CDN (https://cdn.proj.org) into terrio's
/// cache, instead of following the ``TERRIO_NETWORK`` (or ``PROJ_NETWORK``) environment
/// variable.
///
/// Args:
///     enabled: Whether to download grids; ``None`` goes back to the environment variable.
#[pyfunction]
#[pyo3(signature = (enabled))]
fn set_network_enabled(enabled: Option<bool>) {
    terrio::crs::set_network_enabled(enabled);
}

/// Lists the CRSs of the registries terrio carries (EPSG, ESRI and IAU_2015), for searchable CRS
/// pickers, without network or PROJ installation. They are described as GDAL's
/// ``osr.GetCRSInfoListFromDatabase`` describes them, from PROJ 9.9.1's database (EPSG v13.108).
///
/// Every listed CRS resolves: ``f"{authority}:{code}"`` is a CRS terrio's functions take. ESRI
/// CRSs on projections terrio does not compute are left out.
///
/// Args:
///     text: Words the CRSs must match, whatever their case: each in the name, or beginning the
///         code or ``"AUTHORITY:CODE"`` (``"Albers"``, ``"3577"``, ``"EPSG:3577"``,
///         ``"gda94 albers"``). Every CRS when ``None``.
///     authority: An authority (``"EPSG"``, ``"ESRI"`` or ``"IAU_2015"``) or a list of them.
///         Every authority when ``None``.
///     kind: A kind or a list of kinds: ``"geographic_2d"``, ``"geographic_3d"``,
///         ``"geocentric"``, ``"projected"``, ``"vertical"``, ``"compound"`` or ``"other"``.
///         Every kind when ``None``.
///     include_deprecated: Whether to list deprecated CRSs too.
///
/// Returns:
///     list[dict]: One entry per CRS, in order of authority and code: ``authority``, ``code``
///     (int), ``name``, ``kind``, ``deprecated``, ``replaced_by`` (the codes of the CRSs that
///     replace a deprecated EPSG CRS, ``[5105]`` for EPSG:4855), ``area_name`` (str or None),
///     ``bounds`` (``[west, south, east, north]`` in degrees, or None), ``projection_method``
///     (str or None) and ``celestial_body`` (str or None). A deprecated code gives its own CRS,
///     as PROJ does; for GDAL's default (``OSR_USE_NON_DEPRECATED=YES``), pass the code of a
///     single replacement instead.
///
/// Raises:
///     InvalidArgumentError: If an authority or a kind is unknown.
#[pyfunction]
#[pyo3(signature = (text=None, *, authority=None, kind=None, include_deprecated=false))]
fn list_crs<'py>(
    py: Python<'py>,
    text: Option<String>,
    authority: Option<&Bound<'py, PyAny>>,
    kind: Option<&Bound<'py, PyAny>>,
    include_deprecated: bool,
) -> PyResult<Bound<'py, PyAny>> {
    // A string, or a sequence of strings.
    let strings = |v: Option<&Bound<'py, PyAny>>| -> PyResult<Vec<String>> {
        match v {
            None => Ok(Vec::new()),
            Some(v) => match v.extract::<String>() {
                Ok(s) => Ok(vec![s]),
                Err(_) => v.extract::<Vec<String>>(),
            },
        }
    };
    let kinds = strings(kind)?
        .iter()
        .map(|k| k.parse::<terrio::crs::CrsKind>())
        .collect::<Result<Vec<_>, _>>()
        .map_err(terrio::Error::from)
        .py()?;
    let authorities = strings(authority)?;
    terrio::crs::check_authorities(&authorities).map_err(terrio::Error::from).py()?;
    let query = terrio::crs::CrsQuery { authorities, kinds, include_deprecated, text };
    let entries = py.detach_value(|| terrio::crs::list_crs(&query))?;
    let text = serde_json::to_string(&entries).map_err(|e| invalid(e.to_string()))?;
    py.import("json")?.call_method1("loads", (text,))
}

/// Parses a source or destination alpha argument: `None` / `"auto"` for the default,
/// `False` / `0` / `"none"` to disable, `True` / `"last"` for the last band, or a 1-based band
/// index.
fn alpha_arg(v: Option<&Bound<'_, PyAny>>) -> PyResult<AlphaBand> {
    let Some(v) = v else { return Ok(AlphaBand::Auto) };
    if v.is_none() {
        return Ok(AlphaBand::Auto);
    }
    if let Ok(b) = v.extract::<bool>() {
        return Ok(if b { AlphaBand::Last } else { AlphaBand::None });
    }
    if let Ok(n) = v.extract::<isize>() {
        if n < 0 {
            return Err(invalid("alpha band index must be >= 0"));
        }
        return Ok(if n == 0 { AlphaBand::None } else { AlphaBand::Band(n as usize) });
    }
    if let Ok(s) = v.extract::<String>() {
        return match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(AlphaBand::Auto),
            "none" => Ok(AlphaBand::None),
            "last" => Ok(AlphaBand::Last),
            _ => Err(invalid(format!("invalid alpha band option '{s}'; expected 'auto', 'none', 'last', bool, or band index"))),
        };
    }
    Err(invalid("alpha band option must be None, bool, int, or 'auto'/'none'/'last'"))
}

/// Parses a nodata argument: `None` for the datasets' own, `"none"` to ignore them, a number, or
/// one number per band.
fn nodata_arg(v: Option<&Bound<'_, PyAny>>) -> PyResult<Nodata> {
    let Some(v) = v else { return Ok(Nodata::Auto) };
    if let Ok(s) = v.extract::<String>() {
        return Nodata::parse(&s).py();
    }
    if let Ok(x) = v.extract::<f64>() {
        return Ok(Nodata::Values(vec![x]));
    }
    Ok(Nodata::Values(v.extract::<Vec<f64>>().map_err(|_| invalid("nodata is a number, a list of numbers or 'none'"))?))
}

/// The rasters given to an operation: one path or `Raster`, or a sequence of them, with the
/// paths (or made-up names for rasters in memory).
pub(crate) fn input_rasters(py: Python<'_>, src: &Bound<'_, PyAny>) -> PyResult<Vec<(String, Arc<RasterDataset>)>> {
    let items = raster_items(src)?;
    // Sources are told apart by name: rasters in memory get one of their own.
    items
        .iter()
        .enumerate()
        .map(|(k, i)| match raster_path(i)? {
            Some(path) => {
                let raster = crate::with_warnings(py, || terrio::open_raster(&path))?;
                Ok((path, Arc::new(raster)))
            }
            None => Ok((format!("{MEMORY_PREFIX}{k}>"), input_raster(py, i)?)),
        })
        .collect()
}

/// One path or `Raster`, or the items of a sequence of them (not empty).
pub(crate) fn raster_items<'py>(src: &Bound<'py, PyAny>) -> PyResult<Vec<Bound<'py, PyAny>>> {
    let items: Vec<Bound<'py, PyAny>> = if src.is_instance_of::<PyString>()
        || src.is_instance_of::<PyBytes>()
        || src.hasattr("__fspath__")?
        || src.cast::<PyRaster>().is_ok()
    {
        vec![src.clone()]
    } else {
        src.extract().map_err(|_| invalid("expected a path, a terrio.Raster, or a sequence of them"))?
    };
    if items.is_empty() {
        return Err(invalid("no input rasters"));
    }
    Ok(items)
}

/// A raster opened lazily from a path, or a handle sharing a `Raster`'s reader (pixels are not
/// copied).
pub(crate) fn input_lazy_raster(py: Python<'_>, src: &Bound<'_, PyAny>) -> PyResult<terrio::LazyRaster> {
    match raster_path(src)? {
        Some(path) => crate::with_warnings(py, || terrio::open_raster_lazy(&path)),
        None => Ok(src.cast::<PyRaster>().map_err(|_| invalid("expected a path or a terrio.Raster"))?.borrow_mut().inner.shared()),
    }
}

/// The start of the names given to rasters in memory.
const MEMORY_PREFIX: &str = "<terrio.Raster ";

/// Marks `options` to keep `{dst}.msk` when it is one of the Python inputs `srcs` (each a path,
/// lazy `Raster`, or sequence of them).
pub(crate) fn keep_py_source_mask(options: &mut terrio::RasterWriteOptions, dst: &str, srcs: &[&Bound<'_, PyAny>]) {
    for src in srcs {
        if let Ok(Some(path)) = raster_path(src) {
            options.keep_source_mask(dst, &[path]);
        } else if let Ok(r) = src.cast::<PyRaster>() {
            r.borrow().inner.keep_source_mask(options, dst);
        } else if let Ok(items) = raster_items(src) {
            for item in &items {
                if let Ok(Some(path)) = raster_path(item) {
                    options.keep_source_mask(dst, &[path]);
                } else if let Ok(r) = item.cast::<PyRaster>() {
                    r.borrow().inner.keep_source_mask(options, dst);
                }
            }
        }
    }
}

/// Writes an operation's output when a path is given, and wraps it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn finish_raster(
    py: Python<'_>,
    out: RasterDataset,
    dst: Option<&str>,
    format: Option<&str>,
    compress: Option<String>,
    tile_size: Option<u32>,
    bigtiff: bool,
    creation_options: Option<std::collections::BTreeMap<String, String>>,
) -> PyResult<PyRaster> {
    finish_raster_from(py, out, dst, format, compress, tile_size, bigtiff, creation_options, &[])
}

/// [`finish_raster`], keeping `{dst}.msk` when it is one of `sources`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn finish_raster_from(
    py: Python<'_>,
    out: RasterDataset,
    dst: Option<&str>,
    format: Option<&str>,
    compress: Option<String>,
    tile_size: Option<u32>,
    bigtiff: bool,
    creation_options: Option<std::collections::BTreeMap<String, String>>,
    sources: &[&Bound<'_, PyAny>],
) -> PyResult<PyRaster> {
    if let Some(path) = dst {
        let mut o = crate::raster::write_options_with_creation(format, compress, tile_size, bigtiff, creation_options)?;
        keep_py_source_mask(&mut o, path, sources);
        crate::with_warnings(py, || terrio::write_raster_dataset(&out, path, &o))?;
    }
    Ok(PyRaster::from_dataset(out))
}

/// Subsets, resizes, rescales or converts a raster, like `terrio translate` (GDAL's
/// `gdal_translate`).
///
/// Args:
///     src: The raster: a path or a `Raster`.
///     dst: Also write the result to this path, with what `terrio translate` writes (byte for
///         byte for a path written by strips, see Returns; else a COG byte for byte, a GeoTIFF with
///         the same pixels, mask, tags and profile): a COG copies the overviews of a path or lazy
///         `Raster`, and a GeoTIFF or COG keeps its dataset mask, which other formats refuse.
///     bands: The bands to keep, numbered from 1. All by default.
///     ot: The output data type: `"Byte"`, `"Int16"`, `"UInt16"`, `"Int32"`, `"Float32"`...
///     srcwin: A window in pixels, `(col_off, row_off, width, height)`.
///     projwin: A window in georeferenced coordinates, `(ulx, uly, lrx, lry)`.
///     projwin_srs: The CRS of `projwin`.
///     outsize: The output size `(width, height)`, each in pixels or a percentage such as
///         `"50%"`; 0 keeps the aspect ratio.
///     tr: The output resolution `(xres, yres)`: `xres` is negative for a raster mirrored east to
///         west. Not for a rotated raster, as `projwin`.
///     resampling: The resampling when resizing: `"near"`, `"bilinear"`, `"cubic"`,
///         `"cubicspline"`, `"lanczos"`, `"average"`, `"rms"` or `"mode"`.
///     scale: Rescale values: `True` (each band's range to the output type's),
///         `(src_min, src_max)` or `(src_min, src_max, dst_min, dst_max)`.
///     exponent: Apply a power function when rescaling.
///     a_nodata: Assign a nodata value, or `"none"` to remove it.
///     a_srs: Assign a CRS.
///     a_ullr: Assign the bounds `(ulx, uly, lrx, lry)`.
///     overview: The stored resolution to read, as `gdal_translate -ovr`: `"AUTO"` (the default:
///         the overview GDAL's RasterIO chooses for the output size), `"AUTO-n"`, `"NONE"` (full
///         resolution) or a level from 0. Rasters read by window (GeoTIFFs, COGs, Zarr...) are read
///         for the output alone; rasters in memory, and those read whole, at full resolution. A
///         level or nonzero `"AUTO-n"` offset is refused for a path the lazy reader cannot open
///         (read whole by the fallback); `"AUTO-0"` follows `"AUTO"`. On a raster without
///         overviews (an ASCII grid, a `Raster` in memory) a level
///         warns and reads full resolution, as gdal_translate and `terrio translate` do. A `Raster`
///         honours overviews only when opened with `lazy=True`: `open_raster(path)` reads it into
///         memory, without them. With `"AUTO-n"` and no `outsize`/`tr`, the output keeps the
///         window's full-resolution size, as gdal_translate does. An explicit overview level
///         instead uses that level's size when no output size or resolution is supplied.
///     format: The output format's short name, for `dst`.
///     compress: GeoTIFF/COG compression, for `dst`.
///     tile_size: GeoTIFF/COG tile size, for `dst`.
///     bigtiff: Write a BigTIFF, for `dst`.
///     options: Format-specific creation options, as with `Raster.write(options=...)`.
///
/// Returns:
///     Raster: The result: in memory, or opened lazily on `dst` when `src` is a path and `dst` a
///     lossless GeoTIFF or COG named `.tif` or `.tiff`, which is then written a strip of rows at a time.
#[pyfunction]
#[pyo3(signature = (
    src, dst=None, *, bands=None, ot=None, srcwin=None, projwin=None, projwin_srs=None, outsize=None, tr=None,
    resampling=None, scale=None, exponent=None, a_nodata=None, a_srs=None, a_ullr=None, overview=None, format=None,
    compress=None, tile_size=None, bigtiff=false, options=None
))]
#[allow(clippy::too_many_arguments)]
fn translate(
    py: Python<'_>,
    src: &Bound<'_, PyAny>,
    dst: Option<&str>,
    bands: Option<Vec<usize>>,
    ot: Option<&str>,
    srcwin: Option<(f64, f64, f64, f64)>,
    projwin: Option<(f64, f64, f64, f64)>,
    projwin_srs: Option<&str>,
    outsize: Option<(Bound<'_, PyAny>, Bound<'_, PyAny>)>,
    tr: Option<(f64, f64)>,
    resampling: Option<&str>,
    scale: Option<&Bound<'_, PyAny>>,
    exponent: Option<f64>,
    a_nodata: Option<&Bound<'_, PyAny>>,
    a_srs: Option<&str>,
    a_ullr: Option<(f64, f64, f64, f64)>,
    overview: Option<&Bound<'_, PyAny>>,
    format: Option<&str>,
    compress: Option<String>,
    tile_size: Option<u32>,
    bigtiff: bool,
    options: Option<std::collections::BTreeMap<String, String>>,
) -> PyResult<PyRaster> {
    let overview = overview_arg(overview)?;
    let size = |v: &Bound<'_, PyAny>| -> PyResult<Size> {
        match v.extract::<usize>() {
            Ok(n) => Ok(Size::Pixels(n)),
            Err(_) => Size::parse(&v.extract::<String>().map_err(|_| invalid("outsize values are ints or percentages"))?).py(),
        }
    };
    let out_size = outsize.map(|(w, h)| Ok::<_, PyErr>((size(&w)?, size(&h)?))).transpose()?;
    let scale = match scale {
        None => None,
        Some(v) if v.extract::<bool>().is_ok() => v.extract::<bool>()?.then(Scale::default),
        Some(v) => match v.extract::<Vec<f64>>().map_err(|_| invalid("scale is True or a tuple of 2 or 4 numbers"))?[..] {
            [a, b] => Some(Scale { src: Some((a, b)), dst: None }),
            [a, b, c, d] => Some(Scale { src: Some((a, b)), dst: Some((c, d)) }),
            _ => return Err(invalid("scale is True or a tuple of 2 or 4 numbers")),
        },
    };
    let assign_nodata = match a_nodata {
        None => None,
        Some(v) => match v.extract::<f64>() {
            Ok(x) => Some(Some(x)),
            Err(_) if v.extract::<String>().is_ok_and(|s| s.eq_ignore_ascii_case("none")) => Some(None),
            Err(_) => return Err(invalid("a_nodata is a number or 'none'")),
        },
    };
    let o = TranslateOptions {
        bands: bands.unwrap_or_default(),
        output_type: ot.map(terrio::ops::parse_data_type).transpose().py()?,
        src_win: srcwin,
        proj_win: projwin,
        proj_win_srs: srs(projwin_srs)?,
        out_size,
        resolution: tr,
        resampling: resampling.map(Resampling::parse).transpose().py()?,
        scale,
        exponent,
        assign_nodata,
        assign_srs: srs(a_srs)?,
        assign_ullr: a_ullr,
    };
    let write = match dst {
        Some(path) => Some((path, crate::raster::write_options_with_creation(format, compress, tile_size, bigtiff, options)?)),
        None => None,
    };
    // A path to a lossless GeoTIFF or COG is written as `terrio translate` writes it, a strip of rows
    // at a time, and the `Raster` returned is opened lazily on the file, as `mosaic` does: the output
    // is never held whole. A lossy file would change the pixels returned, so it keeps the output in
    // memory, as does a `Raster` source, whose COG would get overviews computed, not its own copied.
    if let Some((path, w)) = &write
        && writes_by_strips(path, w)
        && let Some(source) = raster_path(src)?
    {
        crate::with_warnings(py, || terrio::ops::translate::translate_path_to_file(&source, &o, overview, path, w))?;
        return Ok(PyRaster { inner: py.detach_result(|| terrio::open_raster_lazy(path)).py()? });
    }
    // As `terrio translate`: a raster read by window is read for the output alone (the tiles its
    // window touches, of its bands, from the overview `overview` selects), and one in memory, or
    // that the lazy reader cannot read (GDAL may), whole at full resolution. The core writes
    // `dst`, as the command does: the output alone lacks the source's overviews and mask.
    let out = match raster_path(src)? {
        Some(source) => crate::with_warnings(py, || match &write {
            Some((path, w)) => terrio::ops::translate::translate_path_and_write(&source, &o, overview, path, w),
            None => terrio::ops::translate::translate_path(&source, &o, overview),
        })?,
        None => {
            // A handle sharing the Raster's reader (pixels are not copied), so that the Raster
            // is not borrowed while the GIL is released.
            let mut lazy = input_lazy_raster(py, src)?;
            crate::with_warnings(py, || match &write {
                Some((path, w)) => terrio::ops::translate::translate_lazy_and_write(&mut lazy, &o, overview, path, w),
                None => terrio::ops::translate::translate_lazy(&mut lazy, &o, overview),
            })?
        }
    };
    Ok(PyRaster::from_dataset(out))
}

// The warp runs with the GIL released. Reattach only to invoke the callback, and
// retain its exception until the core has unwound the cancelled operation.
#[derive(Default)]
struct WarpCallbackError(std::sync::Arc<std::sync::Mutex<Option<PyErr>>>);

impl WarpCallbackError {
    fn callback(&self, progress: Py<PyAny>) -> ProgressCallback {
        let raised = self.0.clone();
        ProgressCallback::from(move |fraction| {
            Python::attach(|py| {
                let result = progress.call1(py, (fraction,)).and_then(|value| {
                    let value = value.into_bound(py);
                    Ok(value.is_none() || value.is_truthy()?)
                });
                result.unwrap_or_else(|err| {
                    *raised.lock().unwrap() = Some(err);
                    false
                })
            })
        })
    }

    fn restore<T>(&self, result: PyResult<T>) -> PyResult<T> {
        match self.0.lock().unwrap().take() {
            Some(err) => Err(err),
            None => result,
        }
    }
}

/// Reprojects, resamples, crops or mosaics rasters, like `terrio warp` (GDAL's `gdalwarp`).
///
/// Args:
///     src: The rasters: a path or a `Raster`, or a sequence of them.
///     dst: Also write the result to this path.
///     s_srs: The sources' CRS, overriding what they declare.
///     t_srs: The output CRS: `"EPSG:4326"`, WKT or a PROJ string. By default, the first
///         source's.
///     tr: The output resolution `(xres, yres)`, in output CRS units.
///     te: The output extent `(min_x, min_y, max_x, max_y)`, in output CRS units (or `te_srs`).
///     te_srs: The CRS of `te`.
///     ts: The output size `(width, height)`; 0 computes one from the other.
///     dst_transform: The output geotransform `(x0, a, b, y0, d, e)`, in GDAL's order, for a
///         rotated output grid (or any affine one). Needs `ts`, and excludes `te`, `tr` and
///         `tap`.
///     tap: Align the extent on multiples of `tr`.
///     resampling: `"near"`, `"bilinear"`, `"cubic"`, `"cubicspline"`, `"lanczos"`,
///         `"average"`, `"rms"`, `"mode"`, `"min"`, `"max"`, `"med"`, `"q1"`, `"q3"` or `"sum"`.
///     overview: Source pyramid selection: `"AUTO"` (default), `"AUTO-n"`, `"NONE"` or
///         a zero-based stored level. The output grid still uses full-resolution metadata.
///         With `resampling="sum"`, each pixel of an overview counts for the source pixels it
///         stands for, so that the sum estimates the source's total; `"NONE"` sums the full
///         resolution exactly.
///     srcnodata: The sources' nodata: a number, one per band, or `"none"` to ignore theirs.
///     dstnodata: The output nodata, or `"none"`. By default, the sources'.
///     src_alpha: Source alpha band handling: `None` / `"auto"` (default, uses the last band
///         when tagged `"Alpha"`), `False` / `0` / `"none"` (disable), `True` / `"last"`
///         (force last band as alpha), or a 1-based band index.
///     dst_alpha: Destination alpha band handling: `None` / `"auto"` (default, mirrors a tagged
///         source alpha band), `False` / `0` / `"none"` (disable), `True` / `"last"`
///         (write/append an output alpha band), or a 1-based band index.
///     ot: The output data type.
///     cutline: Polygons masking the sources, as vector data (a path, a `Layer`, a GeoDataFrame,
///         GeoJSON, WKT, Shapely geometries...; see "Vector inputs" in the Python guide).
///     cutline_all_touched: Keep every pixel the cutline touches, not only those whose centre it
///         covers (GDAL's `-wo CUTLINE_ALL_TOUCHED=YES`).
///     crop_to_cutline: Set the output extent to the cutline's. With `cutline_all_touched`, for a
///         source neither reprojected nor rotated, it grows to the source's pixel edges, also with `tr`
///         (where `gdalwarp` takes multiples of `tr`; add `tap=True` for those).
///     et: The maximum error of the approximate transformer, in pixels (0 for exact).
///         A `sum` transforms its output pixels' corners exactly, whatever the threshold.
///     format: The output format's short name, for `dst`.
///     compress: GeoTIFF/COG compression, for `dst`.
///     tile_size: GeoTIFF/COG tile size, for `dst`.
///     bigtiff: Write a BigTIFF, for `dst`.
///     gcps: Ground control points georeferencing the (first) source in place of its
///         geotransform, in its CRS: `(pixel, line, x, y, z)` tuples.
///     order: The GCP polynomial order (1, 2 or 3; 0 picks GDAL's default), as `-order`.
///     gcp_method: How the GCPs georeference the source: `"auto"` (GDAL's choice: a homography
///         from 4 or 5 GCPs, else a polynomial), `"polynomial"`, `"tps"` (as `-tps`) or
///         `"homography"`.
///     rpc: GDAL's `RPC` metadata items georeferencing the (first) source instead, as
///         `gdalwarp -rpc` (its CRS then WGS 84, unless `s_srs`).
///     to: Transformer options, as `gdalwarp -to`: the RPC transformer's `RPC_HEIGHT`,
///         `RPC_HEIGHT_SCALE`, `RPC_DEM`, `RPC_DEMINTERPOLATION`, `RPC_DEM_MISSING_VALUE`,
///         `RPC_DEM_SRS`, `RPC_DEM_APPLY_VDATUM_SHIFT`, `RPC_PIXEL_ERROR_THRESHOLD` and
///         `RPC_MAX_ITERATIONS`, and the coordinate operation's `ALLOW_BALLPARK`, `ONLY_BEST` and
///         `PROMOTE_TO_3D` (`YES` or `NO`); others raise `InvalidArgumentError`.
///     geoloc: Require geolocation-array metadata on each source.
///     geolocation: First source coordinate rasters: `x`, `y`, optional `srs`,
///         `pixel_offset`, `line_offset`, `pixel_step`, `line_step`, `pixel_center`.
///     wo: Warp options, as `gdalwarp -wo`: `SOURCE_EXTRA`, `SAMPLE_STEPS` (`ALL`) and
///         `CUTLINE_ALL_TOUCHED` (`YES` or `NO`; `YES` sets `cutline_all_touched` even where
///         that is left `False`); others raise `InvalidArgumentError`.
///     kernel_version: The GDAL release whose bilinear/cubic resampling to reproduce, "3.12" or
///         "3.13". By default the `TERRIO_GDAL_COMPAT` option's, else "3.13".
///     grid_invariant: Keep values independent of tiles/windows (default). False selects
///         GDAL's chunk-dependent sampling. None follows TERRIO_WARP_GRID.
///     periodic_longitude: Wrap interpolation across the stored edge of a geographic source
///         covering one turn of longitude (default). False keeps it inside the stored columns,
///         for fields that are not continuous across that edge.
///     init: A `Raster` holding the values the output starts from (all its bands, on the output
///         grid, in any type), as GDAL warps without `INIT_DEST`: pixels no valid source pixel
///         reaches keep them. By default the output starts at its nodata value, else 0.
///     options: Format-specific creation options, as with `Raster.write(options=...)`.
///     copy_metadata: Copy the source's metadata items, band descriptions and units (default).
///         False leaves them out, as `gdalwarp -nomd`.
///     progress: Called synchronously with a nondecreasing fraction in [0, 1], at the
///         start, between output chunks or whole sources, and before publication at 1.
///         VRT creation reports only the start and end of planning. None or a truthy
///         return continues. A falsy return other than None raises CancelledError.
///         Callback exceptions propagate. The callback is used only during this call.
///
/// Returns:
///     Raster: The result, in memory.
#[pyfunction]
#[pyo3(signature = (
    src, dst=None, *, s_srs=None, t_srs=None, tr=None, te=None, te_srs=None, ts=None, dst_transform=None, tap=false,
    resampling="near", overview=None, srcnodata=None, dstnodata=None, src_alpha=None, dst_alpha=None, ot=None, cutline=None, cutline_all_touched=false, crop_to_cutline=false, et=0.125,
    format=None, compress=None, tile_size=None, bigtiff=false, options=None, gcps=None, order=0, gcp_method="auto",
    rpc=None, to=None, wo=None, geoloc=false, geolocation=None, kernel_version=None, grid_invariant=None, init=None, _sum_scale=1.0, periodic_longitude=None, copy_metadata=true, progress=None
))]
#[allow(clippy::too_many_arguments)]
fn warp(
    py: Python<'_>,
    src: &Bound<'_, PyAny>,
    dst: Option<&str>,
    s_srs: Option<&str>,
    t_srs: Option<&str>,
    tr: Option<(f64, f64)>,
    te: Option<(f64, f64, f64, f64)>,
    te_srs: Option<&str>,
    ts: Option<(usize, usize)>,
    dst_transform: Option<[f64; 6]>,
    tap: bool,
    resampling: &str,
    overview: Option<&Bound<'_, PyAny>>,
    srcnodata: Option<&Bound<'_, PyAny>>,
    dstnodata: Option<&Bound<'_, PyAny>>,
    src_alpha: Option<&Bound<'_, PyAny>>,
    dst_alpha: Option<&Bound<'_, PyAny>>,
    ot: Option<&str>,
    cutline: Option<&Bound<'_, PyAny>>,
    cutline_all_touched: bool,
    crop_to_cutline: bool,
    et: f64,
    format: Option<&str>,
    compress: Option<String>,
    tile_size: Option<u32>,
    bigtiff: bool,
    options: Option<std::collections::BTreeMap<String, String>>,
    gcps: Option<Vec<GcpTuple>>,
    order: u32,
    gcp_method: &str,
    rpc: Option<std::collections::HashMap<String, String>>,
    to: Option<std::collections::HashMap<String, String>>,
    wo: Option<std::collections::HashMap<String, String>>,
    geoloc: bool,
    geolocation: Option<&Bound<'_, pyo3::types::PyDict>>,
    kernel_version: Option<&str>,
    grid_invariant: Option<bool>,
    init: Option<&Bound<'_, PyAny>>,
    _sum_scale: f64,
    periodic_longitude: Option<bool>,
    copy_metadata: bool,
    progress: Option<Py<PyAny>>,
) -> PyResult<PyRaster> {
    let creation_options = options;
    let virtual_output = dst.is_some_and(|path| {
        format.is_some_and(|f| terrio::formats::RasterDriver::from_name(f) == Some(terrio::formats::RasterDriver::VRT))
            || (format.is_none() && std::path::Path::new(path).extension().is_some_and(|e| e.eq_ignore_ascii_case("vrt")))
    });
    if virtual_output && creation_options.is_some() {
        return Err(invalid("creation options do not apply to a VRT output"));
    }
    if let Some(path) = dst {
        terrio::__private::ensure_vrt_local_output(path, format).py()?;
    }
    if tap && tr.is_none() {
        return Err(invalid("tap needs tr"));
    }
    let cutline = match cutline {
        None => None,
        Some(c) => {
            // Geometries as text are read as the CLI's --cutline reads them: WKT has no CRS, so
            // it is in the sources' CRS; GeoJSON is in WGS 84.
            let layers = match c.extract::<String>() {
                Ok(text) if terrio::memory::is_geometry_text(&text) => vec![terrio::memory::parse_geometry_text(&text, "cutline").py()?],
                _ => input_layers(py, c, None)?,
            };
            let ds = terrio::VectorDataset::new(layers, VectorDriver::GeoJSON);
            Some(Cutline::from_vector(&ds).py()?)
        }
    };
    // Default options warn about an unknown TERRIO_WARP_GRID or TERRIO_GDAL_COMPAT. Drop warnings
    // left by earlier calls, then issue those now: the `with_warnings` calls below would drop them.
    let _ = terrio::warnings::take();
    let cancel = crate::cancel::current_cancellation(py)?;
    if let Some(c) = &cancel {
        c.check().py()?;
    }
    terrio::__private::check_transformer_options(to.iter().flatten().map(|(k, _)| k.as_str()), &[]).py()?;
    let callback_error = WarpCallbackError::default();
    let mut o = WarpOptions {
        progress: progress.map(|callback| callback_error.callback(callback)),
        cancel,
        src_srs: srs(s_srs)?,
        dst_srs: srs(t_srs)?,
        resolution: tr,
        extent: te,
        extent_srs: srs(te_srs)?,
        size: ts,
        dst_transform,
        target_aligned_pixels: tap,
        resampling: Resampling::parse(resampling).py()?,
        overview: overview_arg(overview)?,
        src_nodata: nodata_arg(srcnodata)?,
        dst_nodata: nodata_arg(dstnodata)?,
        src_alpha: alpha_arg(src_alpha)?,
        dst_alpha: alpha_arg(dst_alpha)?,
        output_type: ot.map(terrio::ops::parse_data_type).transpose().py()?,
        cutline,
        cutline_all_touched,
        crop_to_cutline,
        error_threshold: et,
        gcps: crate::raster::parse_gcps(gcps),
        order,
        gcp_method: terrio::ops::gcp::GcpMethod::parse(gcp_method).py()?,
        rpc: rpc.map(crate::rio::parse_rpc).transpose()?,
        transform_options: TransformOptions::from_options(&to.clone().unwrap_or_default().into_iter().collect::<Vec<_>>()).py()?,
        kernel_version: terrio::ops::warp::KernelVersion::parse_or_configured(kernel_version).py()?,
        rpc_options: crate::rio::parse_rpc_options(to)?,
        geoloc,
        // Private: `terrio.rio.warp.reproject` of a dataset opened at an overview level, whose
        // pixels a `sum` counts for the full-resolution pixels they stand for.
        sum_scale: _sum_scale,
        copy_metadata,
        ..Default::default()
    };
    crate::issue_warnings(py, terrio::warnings::take())?;
    if let Some(value) = grid_invariant {
        o.grid_invariant = value;
    }
    if let Some(value) = periodic_longitude {
        o.periodic_longitude = value;
    }
    let mut normalized_wo = std::collections::BTreeMap::new();
    for (k, v) in wo.unwrap_or_default() {
        let key = k.to_ascii_uppercase();
        if normalized_wo.insert(key.clone(), (k, v)).is_some() {
            return Err(invalid(format!("duplicate warp option '{key}'")));
        }
    }
    for (key, (k, v)) in normalized_wo {
        match key.as_str() {
            "SOURCE_EXTRA" => o.source_extra = Some(v.trim().parse().map_err(|_| invalid("SOURCE_EXTRA must be an integer"))?),
            "SAMPLE_STEPS" if v.trim().eq_ignore_ascii_case("ALL") => o.sample_steps_all = true,
            "SAMPLE_STEPS" => return Err(invalid("SAMPLE_STEPS must be ALL")),
            "CUTLINE_ALL_TOUCHED" => {
                let all_touched = match v.trim().to_ascii_uppercase().as_str() {
                    "YES" | "TRUE" | "ON" | "1" => true,
                    "NO" | "FALSE" | "OFF" | "0" => false,
                    _ => return Err(invalid("CUTLINE_ALL_TOUCHED must be YES or NO")),
                };
                if cutline_all_touched && !all_touched {
                    return Err(invalid("cutline_all_touched=True and the warp option CUTLINE_ALL_TOUCHED=NO contradict each other"));
                }
                o.cutline_all_touched = all_touched;
            }
            _ => {
                return Err(invalid(format!("unsupported warp option '{k}' (supported: SOURCE_EXTRA, SAMPLE_STEPS, CUTLINE_ALL_TOUCHED)")));
            }
        }
    }
    // With initial values (rasterio's `reproject(init_dest_nodata=False)`), the sources are warped
    // onto them in memory.
    if let Some(init) = init {
        if geolocation.is_some() {
            return Err(invalid("init is not supported with geolocation arrays"));
        }
        let initial = input_raster(py, init)?;
        let sources = input_rasters(py, src)?;
        let out = callback_error.restore(crate::with_warnings(py, || {
            let refs: Vec<&RasterDataset> = sources.iter().map(|(_, ds)| &**ds).collect();
            terrio::ops::warp::warp_onto(&refs, &o, &initial.raster.data)
        }))?;
        return finish_raster_from(py, out, dst, format, compress, tile_size, bigtiff, creation_options, &[src, init]);
    }
    enum Input {
        File(Box<terrio::LazyRaster>),
        Python(Py<PyRaster>),
    }
    impl terrio::ops::warp::WarpSource for Input {
        fn has_mask(&mut self) -> terrio::Result<bool> {
            match self {
                Self::File(r) => Ok(r.has_mask()),
                Self::Python(obj) => Python::attach(|py| {
                    let r = obj.bind(py).try_borrow().map_err(|e| terrio::Error::InvalidArgument(e.to_string()))?;
                    Ok(r.inner.has_mask())
                }),
            }
        }
        fn read_mask(&mut self, window: Window, overview: Option<usize>) -> terrio::Result<Option<Vec<u8>>> {
            match self {
                Self::File(r) => r.read_mask(window, overview),
                Self::Python(obj) => Python::attach(|py| {
                    let mut r = obj.bind(py).try_borrow_mut().map_err(|e| terrio::Error::InvalidArgument(e.to_string()))?;
                    let lazy = &mut r.inner;
                    py.detach_result(|| lazy.read_mask(window, overview))
                }),
            }
        }
        fn with_dataset(&self, visit: &mut dyn FnMut(&RasterDataset)) -> terrio::Result<bool> {
            match self {
                Self::File(r) => terrio::ops::warp::WarpSource::with_dataset(r.as_ref(), visit),
                // The pixels are shared, not copied: only their `Arc` is taken under the GIL. `visit`
                // (the whole warp, for a raster in memory) then runs with the GIL released.
                Self::Python(obj) => {
                    let shared = Python::attach(|py| {
                        let r = obj.bind(py).try_borrow().map_err(|e| terrio::Error::InvalidArgument(e.to_string()))?;
                        Ok::<_, terrio::Error>(r.inner.shared_dataset())
                    })?;
                    let Some(ds) = shared else { return Ok(false) };
                    visit(&ds);
                    Ok(true)
                }
            }
        }
        fn info(&mut self) -> terrio::Result<terrio::ops::warp::WarpSourceInfo> {
            match self {
                Self::File(r) => terrio::ops::warp::WarpSource::info(r.as_mut()),
                Self::Python(obj) => Python::attach(|py| {
                    let mut r = obj.bind(py).try_borrow_mut().map_err(|e| terrio::Error::InvalidArgument(e.to_string()))?;
                    terrio::ops::warp::WarpSource::info(&mut r.inner)
                }),
            }
        }
        fn overview_geo_transform(&mut self, overview: usize) -> Option<[f64; 6]> {
            match self {
                Self::File(r) => terrio::ops::warp::WarpSource::overview_geo_transform(r.as_mut(), overview),
                // A raster in use here is in use for the window reads that follow, which refuse it:
                // the warp fails rather than read the scaled level.
                Self::Python(obj) => Python::attach(|py| {
                    let mut r = obj.bind(py).try_borrow_mut().ok()?;
                    terrio::ops::warp::WarpSource::overview_geo_transform(&mut r.inner, overview)
                }),
            }
        }
        fn read_window(&mut self, window: Window, options: &WindowOptions) -> terrio::Result<RasterDataset> {
            match self {
                Self::File(r) => r.read_window(window, options),
                Self::Python(obj) => Python::attach(|py| {
                    let mut r = obj.bind(py).try_borrow_mut().map_err(|e| terrio::Error::InvalidArgument(e.to_string()))?;
                    let lazy = &mut r.inner;
                    py.detach_result(|| lazy.read_window(window, options))
                }),
            }
        }
    }
    enum Arg {
        Path(String),
        Raster(Py<PyRaster>),
    }
    let items: Vec<Bound<'_, PyAny>> = if src.cast::<PyRaster>().is_ok() || src.extract::<std::path::PathBuf>().is_ok() {
        vec![src.clone()]
    } else {
        src.extract().map_err(|_| invalid("expected a raster path, Raster, or sequence of them"))?
    };
    let args = items
        .iter()
        .map(|v| {
            if let Ok(r) = v.extract::<Py<PyRaster>>() {
                return Ok(Arg::Raster(r));
            }
            let p = v.extract::<std::path::PathBuf>().map_err(|_| invalid("expected a raster path or Raster"))?;
            Ok(Arg::Path(p.into_os_string().into_string().map_err(|_| invalid("raster paths must be UTF-8"))?))
        })
        .collect::<PyResult<Vec<_>>>()?;
    if args.is_empty() {
        return Err(invalid("no input rasters"));
    }
    if let Some(path) = dst.filter(|_| virtual_output) {
        if geolocation.is_some() {
            return Err(terrio::Error::Unsupported("serialized geolocation transformer".into())).py();
        }
        let source = match args.as_slice() {
            [Arg::Path(path)] => path.clone(),
            _ => return Err(invalid("serialized warped VRT output needs a single source path")),
        };
        let options = crate::raster::write_options_with_creation(format, compress, tile_size, bigtiff, creation_options)?;
        callback_error.restore(crate::with_warnings(py, || terrio::ops::warp::warp_to_path(&[source], &o, path, &options)))?;
        return Ok(PyRaster { inner: py.detach_result(|| terrio::open_raster_lazy(path)).py()? });
    }
    let first_path = match &args[0] {
        Arg::Path(path) => Some(path.clone()),
        Arg::Raster(_) => None,
    };
    let mut inputs = args
        .into_iter()
        .map(|arg| match arg {
            Arg::Path(path) => py.detach_result(|| terrio::open_raster_lazy(&path)).py().map(Box::new).map(Input::File),
            Arg::Raster(raster) => Ok(Input::Python(raster)),
        })
        .collect::<PyResult<Vec<_>>>()?;
    if let Some(g) = geolocation {
        let (width, height) = match &inputs[0] {
            Input::File(reader) => (reader.width(), reader.height()),
            Input::Python(obj) => {
                let raster = obj.bind(py).try_borrow()?;
                (raster.inner.width(), raster.inner.height())
            }
        };
        for (key, _) in g.iter() {
            let key = key.extract::<String>()?;
            if !["x", "y", "srs", "x_band", "y_band", "pixel_offset", "line_offset", "pixel_step", "line_step", "pixel_center"]
                .contains(&key.as_str())
            {
                return Err(invalid(format!("unknown geolocation option '{key}'")));
            }
        }
        let x = g.get_item("x")?.ok_or_else(|| invalid("geolocation needs x and y rasters"))?;
        let y = g.get_item("y")?.ok_or_else(|| invalid("geolocation needs x and y rasters"))?;
        let xs = input_rasters(py, &x)?;
        let ys = input_rasters(py, &y)?;
        if xs.len() != 1 || ys.len() != 1 {
            return Err(invalid("geolocation needs one x and one y raster"));
        }
        let number = |key: &str, default: f64| -> PyResult<f64> {
            g.get_item(key)?.map(|v| v.extract::<f64>()).transpose().map(|v| v.unwrap_or(default))
        };
        let metadata = terrio::Geolocation {
            srs: g.get_item("srs")?.map(|v| v.extract::<String>()).transpose()?.unwrap_or_else(|| "EPSG:4326".into()),
            x_dataset: String::new(),
            y_dataset: String::new(),
            x_band: g.get_item("x_band")?.map(|v| v.extract::<usize>()).transpose()?.unwrap_or(1),
            y_band: g.get_item("y_band")?.map(|v| v.extract::<usize>()).transpose()?.unwrap_or(1),
            pixel_offset: number("pixel_offset", 0.0)?,
            line_offset: number("line_offset", 0.0)?,
            pixel_step: number("pixel_step", 1.0)?,
            line_step: number("line_step", 1.0)?,
            pixel_center: g.get_item("pixel_center")?.map(|v| v.extract::<bool>()).transpose()?.unwrap_or(false),
        };
        o.geolocation = Some(terrio::ops::geolocation::GeolocationTransformer::new(&metadata, &xs[0].1, &ys[0].1, width, height).py()?);
    }
    let out = callback_error.restore(crate::with_warnings(py, || {
        let prepared = if let Some(path) = first_path.as_deref() {
            let header = terrio::ops::warp::WarpSource::info(&mut inputs[0])?.raster;
            terrio::ops::warp::with_file_gcps(&o, path, &header)?
        } else {
            std::borrow::Cow::Borrowed(&o)
        };
        let mut refs = inputs.iter_mut().map(|r| r as &mut dyn terrio::ops::warp::WarpSource).collect::<Vec<_>>();
        terrio::ops::warp::warp_sources(&mut refs, &prepared)
    }))?;
    finish_raster_from(py, out, dst, format, compress, tile_size, bigtiff, creation_options, &[src])
}

/// Mosaics rasters into one, like `terrio mosaic` (GDAL's `gdalbuildvrt` then
/// `gdal_translate`). A `.vrt` destination without `format`, or `format="VRT"`, is written as a
/// virtual mosaic referencing the sources, which must then be paths.
///
/// Args:
///     srcs: The rasters: paths or `Raster`s.
///     dst: Also write the mosaic to this path (a `.vrt`, or `format="VRT"`, writes a virtual mosaic; a
///         `format` other than VRT writes that format whatever the extension). A lossless
///         GeoTIFF or COG of sources given as paths, named `.tif` or `.tiff` and not an existing file the
///         command writes in place (hard-linked, of another group, in a folder that refuses new
///         files), is what `terrio mosaic` writes with the same options, by strips of rows (sources
///         in different CRSs, or one that is `dst`, are read whole), and the `Raster` returned
///         reads the file.
///     resolution: `"highest"`, `"lowest"` or `"average"` of the sources' resolutions.
///     tr: The output resolution `(xres, yres)`, overriding `resolution`.
///     te: The output extent `(min_x, min_y, max_x, max_y)`.
///     tap: Align the extent on multiples of the resolution.
///     separate: Put each source in its own band instead of mosaicking them.
///     bands: The bands to use, numbered from 1.
///     nodata: Ignore source pixels with this value and use it as the output nodata.
///     srcnodata: The sources' nodata: a number, one per band, or `"none"`.
///     dstnodata: The output nodata, or `"none"`. By default, the sources'.
///     resampling: The resampling when sources are resampled or reprojected.
///     t_srs: The output CRS; sources in other CRSs are reprojected. By default, the first
///         source's.
///     format: The output format's short name, for `dst`.
///     compress: GeoTIFF/COG compression, for `dst`.
///     tile_size: GeoTIFF/COG tile size, for `dst`.
///     bigtiff: Write a BigTIFF, for `dst`.
///     options: Format-specific creation options, as with `Raster.write(options=...)`.
///
/// Returns:
///     Raster | None: The mosaic, in memory, or read lazily from `dst` when it is a lossless
///     `.tif` or `.tiff` GeoTIFF or COG written from paths (see `dst`), with the COG's overviews,
///     which reads at a lower resolution use as on any COG opened; `None` when a virtual mosaic
///     (VRT) was written.
#[pyfunction]
#[pyo3(signature = (
    srcs, dst=None, *, resolution="average", tr=None, te=None, tap=false, separate=false, bands=None, nodata=None,
    srcnodata=None, dstnodata=None, resampling="near", t_srs=None, format=None, compress=None, tile_size=None,
    bigtiff=false, options=None
))]
#[allow(clippy::too_many_arguments)]
fn mosaic(
    py: Python<'_>,
    srcs: &Bound<'_, PyAny>,
    dst: Option<&str>,
    resolution: &str,
    tr: Option<(f64, f64)>,
    te: Option<(f64, f64, f64, f64)>,
    tap: bool,
    separate: bool,
    bands: Option<Vec<usize>>,
    nodata: Option<&Bound<'_, PyAny>>,
    srcnodata: Option<&Bound<'_, PyAny>>,
    dstnodata: Option<&Bound<'_, PyAny>>,
    resampling: &str,
    t_srs: Option<&str>,
    format: Option<&str>,
    compress: Option<String>,
    tile_size: Option<u32>,
    bigtiff: bool,
    options: Option<std::collections::BTreeMap<String, String>>,
) -> PyResult<Option<PyRaster>> {
    let resolution = match tr {
        Some((x, y)) => ResolutionStrategy::User(x, y),
        None => ResolutionStrategy::parse(resolution).py()?,
    };
    let nodata = nodata.map(|n| nodata_arg(Some(n))).transpose()?;
    let pick = |v: Option<&Bound<'_, PyAny>>| -> PyResult<Nodata> {
        match (v, &nodata) {
            (Some(v), _) => nodata_arg(Some(v)),
            (None, Some(n)) => Ok(n.clone()),
            (None, None) => Ok(Nodata::Auto),
        }
    };
    let o = MosaicOptions {
        resolution,
        extent: te,
        target_aligned_pixels: tap,
        separate,
        bands: bands.unwrap_or_default(),
        src_nodata: pick(srcnodata)?,
        dst_nodata: pick(dstnodata)?,
        resampling: Resampling::parse(resampling).py()?,
        dst_srs: srs(t_srs)?,
    };
    // As `terrio mosaic` decides: the format wins, else the extension.
    let vrt_dst = dst.filter(|path| match format {
        Some(f) => terrio::formats::RasterDriver::from_name(f) == Some(terrio::formats::RasterDriver::VRT),
        None => path.to_ascii_lowercase().ends_with(".vrt"),
    });
    if options.is_some() && vrt_dst.is_some() {
        return Err(invalid("creation options do not apply to a VRT output"));
    }
    if let Some(path) = dst {
        terrio::__private::ensure_vrt_local_output(path, format).py()?;
    }
    if let Some(path) = vrt_dst {
        // Only the headers of the sources are read, not their pixels.
        let mut inputs = Vec::new();
        for item in raster_items(srcs)? {
            let Some(src_path) = raster_path(&item)? else {
                return Err(invalid("a virtual mosaic references its sources: give them as paths"));
            };
            if src_path == path || terrio::ops::overwrites(path, std::slice::from_ref(&src_path)) {
                return Err(invalid("a virtual mosaic cannot overwrite one of its sources"));
            }
            let source = crate::with_warnings(py, || terrio::open_raster_lazy_or_whole(&src_path))?;
            inputs.push((src_path, source.into_lazy().header()));
        }
        py.detach_result(|| {
            let sources: Vec<MosaicSource> = inputs.iter().map(|(p, ds)| MosaicSource { path: p.clone(), ds }).collect();
            let dir = std::path::Path::new(path).parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(std::path::Path::new("."));
            Ok(std::fs::write(path, terrio::ops::mosaic::build_vrt(&sources, &o, Some(dir))?.to_xml())?)
        })
        .py()?;
        return Ok(None);
    }
    // Paths to a lossless GeoTIFF or COG, as `terrio mosaic` does: the sources are read by windows
    // and the file is written a strip of rows at a time, so neither the sources nor the mosaic are
    // held whole (a COG's whole mosaic and its write took 4.5 times the raster, whatever the memory
    // limit). The `Raster` returned is opened lazily on the file, as `terrio.dem` and `pansharpen`
    // do. Other formats are written whole by the command, and a lossy file would change the pixels
    // returned, so they keep the mosaic in memory.
    if let Some(path) = dst {
        let paths = raster_items(srcs)?.iter().map(raster_path).collect::<PyResult<Option<Vec<String>>>>()?;
        if let Some(paths) = paths {
            let write = crate::raster::write_options_with_creation(format, compress.clone(), tile_size, bigtiff, options.clone())?;
            if writes_by_strips(path, &write) {
                crate::with_warnings(py, || terrio::ops::mosaic::mosaic_to_path(&paths, &o, path, &write))?;
                return Ok(Some(PyRaster { inner: py.detach_result(|| terrio::open_raster_lazy(path)).py()? }));
            }
        }
    }
    let inputs = input_rasters(py, srcs)?;
    let out = py
        .detach_result(|| {
            let sources: Vec<MosaicSource> = inputs.iter().map(|(p, ds)| MosaicSource { path: p.clone(), ds }).collect();
            terrio::ops::mosaic::mosaic(&sources, &o)
        })
        .py()?;
    finish_raster_from(py, out, dst, format, compress, tile_size, bigtiff, options, &[srcs]).map(Some)
}

/// Whether `mosaic` and `translate` write `path` by strips, as their commands do, and return the
/// `Raster` opened lazily on it: a GeoTIFF or COG ([`stores_pixels_exactly`] with `write`, and
/// [`streams_to`] `path`) that the raster drivers allowed ([`terrio::formats::allowed_drivers`])
/// let it be read back by: a GeoTIFF's content is GTIFF, whatever its name.
fn writes_by_strips(path: &str, write: &terrio::RasterWriteOptions) -> bool {
    let readable = terrio::formats::allowed_drivers(Some(terrio::formats::Kind::Raster))
        .is_none_or(|list| list.iter().any(|d| terrio::formats::canonical_driver_name(d) == "GTIFF"));
    readable
        && matches!(
            write.driver.or_else(|| terrio::formats::RasterDriver::for_extension(path)),
            Some(terrio::formats::RasterDriver::GTiff | terrio::formats::RasterDriver::Cog)
        )
        && stores_pixels_exactly(write)
        && streams_to(path)
}

/// Whether an output may be written to `path` by strips and read back: a `.tif` or `.tiff` name (the
/// `Raster` returned is opened from its extension, which a raster allow-list also checks), and no
/// file that the command writes in place (other hard links, another owner or group, a folder that
/// refuses new files): a source that fails to read would empty it, where the whole-in-memory path
/// leaves it as it was.
fn streams_to(path: &str) -> bool {
    let name = path.to_ascii_lowercase();
    (name.ends_with(".tif") || name.ends_with(".tiff")) && terrio::ops::mosaic::output_survives_a_failed_mosaic(path)
}

/// Whether a GeoTIFF or COG written with `write` holds the pixels it is given as they are: no
/// compression, or a lossless one (LERC without a `MAX_Z_ERROR`), and no creation option that changes
/// values (`NBITS`, `JPEG_QUALITY`, `MAX_Z_ERROR`...). Only these options are known to leave them as they are; any other keeps the
/// output in memory, so that the `Raster` returned is the output computed, not the one stored.
fn stores_pixels_exactly(write: &terrio::RasterWriteOptions) -> bool {
    const LOSSLESS: [&str; 9] = ["NONE", "DEFLATE", "ZIP", "LZW", "ZSTD", "PACKBITS", "LERC", "LERC_DEFLATE", "LERC_ZSTD"];
    const NEUTRAL: [&str; 14] = [
        "TILED",
        "BLOCKXSIZE",
        "BLOCKYSIZE",
        "BLOCKSIZE",
        "BIGTIFF",
        "PREDICTOR",
        "ZLEVEL",
        "ZSTD_LEVEL",
        "NUM_THREADS",
        "INTERLEAVE",
        "OVERVIEWS",
        "OVERVIEW_RESAMPLING",
        "RESAMPLING",
        "SPARSE_OK",
    ];
    let lossless = |name: &str| LOSSLESS.contains(&name.to_ascii_uppercase().as_str());
    write.compression.as_deref().is_none_or(lossless)
        && write.creation_options.iter().all(|(key, value)| {
            let key = key.to_ascii_uppercase();
            if key == "COMPRESS" { lossless(value) } else { NEUTRAL.contains(&key.as_str()) }
        })
}

/// Refuses, before it is read, a `sum`'s source window of `pixels` pixels of `pixel_bytes` bytes
/// (all its bands) whose estimated memory exceeds `TERRIO_WARP_SUM_MAX_BYTES`.
#[pyfunction]
fn _check_sum_window(pixels: u64, pixel_bytes: usize) -> PyResult<()> {
    terrio::ops::warp::check_sum_budget(terrio::ops::warp::sum_estimate(pixels, pixel_bytes)).py()
}

/// Whether `RegionWarp._warp_from` converts a source window of data type `src` to the working type
/// `work` (names such as `"float32"`), which `terrio::ops::warp::window::converts` decides:
/// `terrio.rio.WarpedVRT` asks it before taking that path, and converts every other window itself
/// on the Python path. False for a name outside the ten integer and float types.
#[pyfunction]
fn _window_converts(src: &str, work: &str) -> bool {
    match (terrio::ops::parse_data_type(src), terrio::ops::parse_data_type(work)) {
        (Ok(src), Ok(work)) => warp_window::converts(src, work),
        _ => false,
    }
}

/// A source level (a raster or one of its overviews) warped into a grid one region at a time, as
/// GDAL's warped VRT warps its blocks: each region is one `WarpRegionToBuffer()` from the source
/// window GDAL's `ComputeSourceWindow()` gives for it. The engine of `terrio.rio.vrt.WarpedVRT`.
///
/// Args:
///     src_size: The source level's `(width, height)`.
///     src_transform: The source level's geotransform, in GDAL's order.
///     src_crs: The source CRS.
///     dst_crs: The grid's CRS.
///     dst_transform: The grid's geotransform, in GDAL's order.
///     resampling: The warp's resampling method (`"nearest"`, `"bilinear"`...).
///     error_threshold: The approximate transformer's maximum error, in pixels (0: exact).
///     dtype: The output data type, as GDAL names it (`"UInt16"`...).
///     src_nodata: One source nodata value (or None) per band.
///     dst_nodata: The output nodata value.
///     gcps: GCPs georeferencing the source instead of `src_transform`, with `gcp_order` and
///         `gcp_method`.
///     rpc: GDAL's `RPC` metadata items georeferencing the source instead of `src_transform`
///         (positions in `src_crs`, WGS 84 as GDAL has it), with the RPC transformer's
///         `rpc_options` (`RPC_HEIGHT`, `RPC_DEM`...).
///     kernel_version: The GDAL release whose bilinear/cubic resampling to reproduce, "3.12" or
///         "3.13". By default the `TERRIO_GDAL_COMPAT` option's, else "3.13".
///     grid_invariant: Keep values independent of tiles/windows (default). False selects
///         GDAL's chunk-dependent sampling. None follows TERRIO_WARP_GRID.
///     periodic_longitude: Wrap interpolation across the stored edge of a geographic source
///         covering one turn of longitude (default). False keeps it inside the stored columns,
///         for fields that are not continuous across that edge.
///     sum_scale: With `sum`, the full-resolution pixels each pixel of the source level stands
///         for, `(W / w) * (H / h)` for a `w` x `h` overview of a `W` x `H` raster: each source
///         value counts that many times. 1 by default; a positive number.
#[pyclass(module = "terrio", name = "RegionWarp", frozen)]
pub struct PyRegionWarp {
    inner: RegionWarp,
    bands: usize,
}

#[pymethods]
impl PyRegionWarp {
    #[new]
    #[pyo3(signature = (src_size, src_transform, src_crs, dst_crs, dst_transform, resampling, error_threshold, dtype, src_nodata, dst_nodata=None, gcps=None, gcp_order=0, gcp_method="auto", rpc=None, rpc_options=None, kernel_version=None, sum_scale=1.0, grid_invariant=None, periodic_longitude=None, source_extra=None, sample_steps_all=false, resolve_working_type=false, transform_options=None))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        py: Python<'_>,
        src_size: (usize, usize),
        src_transform: [f64; 6],
        src_crs: &str,
        dst_crs: &str,
        dst_transform: [f64; 6],
        resampling: &str,
        error_threshold: f64,
        dtype: &str,
        src_nodata: Vec<Option<f64>>,
        dst_nodata: Option<f64>,
        gcps: Option<Vec<crate::raster::GcpTuple>>,
        gcp_order: u32,
        gcp_method: &str,
        rpc: Option<std::collections::HashMap<String, String>>,
        rpc_options: Option<std::collections::HashMap<String, String>>,
        kernel_version: Option<&str>,
        sum_scale: f64,
        grid_invariant: Option<bool>,
        periodic_longitude: Option<bool>,
        source_extra: Option<usize>,
        sample_steps_all: bool,
        resolve_working_type: bool,
        transform_options: Option<std::collections::HashMap<String, String>>,
    ) -> PyResult<Self> {
        if !(sum_scale.is_finite() && sum_scale > 0.0) {
            return Err(invalid(format!("sum_scale must be a positive number, not {sum_scale}")));
        }
        let bands = src_nodata.len();
        let kernel_version = terrio::ops::warp::KernelVersion::parse_or_configured(kernel_version).py()?;
        let grid_invariant = grid_invariant.unwrap_or_else(|| WarpOptions::default().grid_invariant);
        let periodic_longitude = periodic_longitude.unwrap_or_else(|| WarpOptions::default().periodic_longitude);
        let (src_srs, dst_srs) = (SpatialRef::parse_literal(src_crs).py()?, SpatialRef::parse_literal(dst_crs).py()?);
        let (resampling, dtype) = (Resampling::parse(resampling).py()?, terrio::ops::parse_data_type(dtype).py()?);
        let transform_options = transform_options.map(|o| crate::rio::parse_transform_options(Some(o))).transpose()?;
        let operation = |warp: RegionWarp| match &transform_options {
            Some(o) => warp.with_transform_options(&src_srs, &dst_srs, o),
            None => Ok(warp),
        };
        if let (None, Some(rpc)) = (&gcps, rpc) {
            // RPCs georeference the source instead of `src_transform` (a DEM is read here).
            let rpc = crate::rio::parse_rpc(rpc)?;
            let options = crate::rio::parse_rpc_options(rpc_options)?;
            let t = py.detach_result(|| terrio::ops::rpc::RpcTransformer::new(&rpc, &options)).py()?;
            let inner = RegionWarp::with_rpc(
                src_size,
                t,
                &src_srs,
                &dst_srs,
                dst_transform,
                resampling,
                error_threshold,
                dtype,
                src_nodata,
                dst_nodata,
            )
            .and_then(operation)
            .py()?;
            return Ok(Self {
                bands,
                inner: inner
                    .with_kernel_version(kernel_version)
                    .with_grid_invariance(grid_invariant)
                    .with_periodic_longitude(periodic_longitude)
                    .with_sum_scale(sum_scale)
                    .with_source_extra(source_extra)
                    .with_sample_steps_all(sample_steps_all)
                    .with_resolved_working_type(resolve_working_type),
            });
        }
        let inner = match gcps {
            // GCPs georeference the source instead of `src_transform`.
            Some(gcps) => {
                let gcps = crate::raster::parse_gcps(Some(gcps));
                let method = terrio::ops::gcp::GcpMethod::parse(gcp_method).py()?;
                let t = terrio::ops::gcp::GcpTransformer::new(&gcps, method, gcp_order).py()?;
                RegionWarp::with_gcps(
                    src_size,
                    t,
                    &src_srs,
                    &dst_srs,
                    dst_transform,
                    resampling,
                    error_threshold,
                    dtype,
                    src_nodata,
                    dst_nodata,
                )
            }
            None => RegionWarp::new(
                src_size,
                src_transform,
                &src_srs,
                &dst_srs,
                dst_transform,
                resampling,
                error_threshold,
                dtype,
                src_nodata,
                dst_nodata,
            ),
        }
        .and_then(operation)
        .py()?;
        Ok(Self {
            bands,
            inner: inner
                .with_kernel_version(kernel_version)
                .with_grid_invariance(grid_invariant)
                .with_periodic_longitude(periodic_longitude)
                .with_sum_scale(sum_scale)
                .with_source_extra(source_extra)
                .with_sample_steps_all(sample_steps_all)
                .with_resolved_working_type(resolve_working_type),
        })
    }

    /// The source window `(x, y, width, height)` a region `(x, y, width, height)` of the grid
    /// reads, or None when the region cannot be transformed. Empty outside the source. A large
    /// region's window may hold a margin around what its kernels read.
    ///
    /// Computed without the GIL: transforming a large region's pixels can take a sizable share
    /// of a `WarpedVRT` read, during which other Python threads keep running.
    fn source_window(&self, py: Python<'_>, region: (usize, usize, usize, usize)) -> PyResult<Option<(usize, usize, usize, usize)>> {
        let cancel = crate::cancel::current_cancellation(py)?;
        if let Some(c) = &cancel {
            c.check().py()?;
        }
        let inner = &self.inner;
        let out = py.detach_result(|| inner.source_window_checked(region)).py()?;
        if let Some(c) = &cancel {
            c.check().py()?;
        }
        Ok(out)
    }

    /// Warps a region of the grid from its source window.
    ///
    /// Args:
    ///     region: `(x, y, width, height)` in the grid.
    ///     window: The region's source window, as `source_window` gives it.
    ///     data: The window's pixels, `(bands, height, width)`, in the source's dtype.
    ///         Read in place with the GIL held when C-contiguous and not writeable. Callers must
    ///         exclude native writers already running outside the GIL. Copied first otherwise,
    ///         with the GIL released during the warp.
    ///     mask: The window's per-dataset mask (non-zero where valid), used without nodata.
    ///     init: The value of pixels no valid source pixel reaches.
    ///     padded_scale: Compute the kernel's scale from the padded source window, as GDAL's
    ///         warped VRT does when it warps a read straight into the buffer.
    ///     src_nodata: Optional per-band source nodata values when warping a subset of bands.
    ///     progress: Optional callback invoked synchronously with intermediate fractions in `(0, 1)`.
    ///
    /// Returns:
    ///     tuple: The region's pixels `(bands, height, width)` and a bool array `(height, width)`
    ///     of the pixels warped.
    #[pyo3(signature = (region, window, data, mask=None, init=0.0, padded_scale=false, src_nodata=None, *, progress=None))]
    #[allow(clippy::too_many_arguments)]
    fn warp<'py>(
        &self,
        py: Python<'py>,
        region: (usize, usize, usize, usize),
        window: (usize, usize, usize, usize),
        data: &Bound<'py, PyUntypedArray>,
        mask: Option<&Bound<'py, PyUntypedArray>>,
        init: f64,
        padded_scale: bool,
        src_nodata: Option<Vec<Option<f64>>>,
        progress: Option<Py<PyAny>>,
    ) -> PyResult<(Bound<'py, PyAny>, Bound<'py, PyAny>)> {
        let cancel = crate::cancel::current_cancellation(py)?;
        if let Some(c) = &cancel {
            c.check().py()?;
        }
        let callback_error = WarpCallbackError::default();
        let progress_cb = progress.map(|cb| callback_error.callback(cb));
        let mask: Option<Vec<bool>> = match mask {
            None => None,
            Some(m) => Some(match crate::raster::from_numpy(m)? {
                terrio::raster::RasterData::U8(v) => v.into_iter().map(|x| x != 0).collect(),
                other => other.to_f64_vec().into_iter().map(|x| x != 0.0).collect(),
            }),
        };
        let out_bands = src_nodata.as_ref().map_or(self.bands, Vec::len);
        let inner = &self.inner;
        let result = if cancel.is_some() || progress_cb.is_some() {
            // Release the GIL when cooperative cancellation or progress callbacks are active so
            // other threads can set tokens and callbacks cannot observe a borrowed NumPy slice.
            let owned = crate::raster::from_numpy(data)?;
            Ok(py.detach_result(|| match src_nodata.as_deref() {
                Some(nd) => inner.warp_bands_with_progress(
                    region,
                    window,
                    &owned,
                    mask.as_deref(),
                    nd,
                    init,
                    padded_scale,
                    cancel.as_ref(),
                    progress_cb.as_ref(),
                ),
                None => inner.warp_with_progress(
                    region,
                    window,
                    &owned,
                    mask.as_deref(),
                    init,
                    padded_scale,
                    cancel.as_ref(),
                    progress_cb.as_ref(),
                ),
            }))
        } else {
            crate::raster::with_numpy(data, |data, borrowed| {
                let warp = || match src_nodata.as_deref() {
                    Some(nd) => inner.warp_bands(region, window, data, mask.as_deref(), nd, init, padded_scale),
                    None => inner.warp(region, window, data, mask.as_deref(), init, padded_scale),
                };
                if borrowed {
                    // Preserve detach_result's panic conversion without releasing the GIL or
                    // invoking Python callbacks while the NumPy slice is borrowed.
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(warp)).unwrap_or_else(|p| Err(crate::panicked(p)))
                } else {
                    py.detach_result(warp)
                }
            })
        };
        // The NumPy borrow has ended. Forward warnings on success and failure before converting
        // errors or arrays, since Python loggers may reenter terrio or mutate aliases.
        crate::pass_on_http_retries(py);
        crate::pass_on_nodata_warnings(py);
        let (out, written) = callback_error.restore(result?.py())?;
        region_arrays(py, region, out_bands, out, written)
    }

    /// Reads a region's source window from a `Raster` and warps the region from it, the GIL
    /// released for both: the window stays in Rust, so no Python object refers to it and nothing
    /// can change it while it is warped. The window is read and made valid as
    /// `terrio.rio.WarpedVRT._source_window` reads it; the `Raster` is borrowed for the read only.
    ///
    /// Args:
    ///     raster: The source `Raster`.
    ///     level: The overview to read the window from, or None for the full resolution.
    ///     region: `(x, y, width, height)` in the grid.
    ///     window: The region's source window, as `source_window` gives it, in `level`'s pixels.
    ///     bands: The bands to read, numbered from 1.
    ///     init: The value of pixels no valid source pixel reaches.
    ///     padded_scale: As for `warp`.
    ///     dtype: The working type the window is converted to first, as
    ///         `terrio::ops::warp::window::convert` converts it, or None to warp it in the
    ///         raster's own type. Not a float type into an integer type whose limits it does not
    ///         hold exactly (float32 into 32- or 64-bit integers, float64 into 64-bit ones).
    ///     alpha: The band, among `bands` and numbered from 1, whose zero values mark the pixels
    ///         left out, or None.
    ///     dataset_mask: Whether the raster's own mask of the window marks the valid pixels
    ///         (non-zero), used without `alpha`.
    ///     src_nodata: Optional per-band source nodata values when warping a subset of bands;
    ///         length must match `bands`.
    ///
    /// Returns:
    ///     tuple: As for `warp`.
    ///
    /// Raises:
    ///     ResourceLimitError: If reading the window exceeds a resource limit or available memory.
    ///     RasterioIOError: If the window cannot be read, as `DatasetReader._read_level` raises it.
    #[pyo3(name = "_warp_from", signature = (raster, level, region, window, bands, init=0.0, padded_scale=false, dtype=None, alpha=None, dataset_mask=false, src_nodata=None, *, progress=None))]
    #[allow(clippy::too_many_arguments)]
    fn warp_from<'py>(
        &self,
        py: Python<'py>,
        raster: &Bound<'py, PyRaster>,
        level: Option<usize>,
        region: (usize, usize, usize, usize),
        window: (usize, usize, usize, usize),
        bands: Vec<usize>,
        init: f64,
        padded_scale: bool,
        dtype: Option<&str>,
        alpha: Option<usize>,
        dataset_mask: bool,
        src_nodata: Option<Vec<Option<f64>>>,
        progress: Option<Py<PyAny>>,
    ) -> PyResult<(Bound<'py, PyAny>, Bound<'py, PyAny>)> {
        let cancel = crate::cancel::current_cancellation(py)?;
        if let Some(c) = &cancel {
            c.check().py()?;
        }
        let callback_error = WarpCallbackError::default();
        let progress_cb = progress.map(|cb| callback_error.callback(cb));
        let work = dtype.map(terrio::ops::parse_data_type).transpose().py()?;
        if let Some(ref nd) = src_nodata {
            if nd.is_empty() {
                return Err(invalid("no bands to warp"));
            }
            if nd.len() != bands.len() {
                return Err(invalid(format!("src_nodata length {} does not match {} bands", nd.len(), bands.len())));
            }
        }
        if alpha.is_some_and(|a| a == 0 || a > bands.len()) {
            return Err(invalid(format!("alpha must be one of the {} bands read", bands.len())));
        }
        let out_bands = src_nodata.as_ref().map_or(self.bands, Vec::len);
        if region.2 == 0 || region.3 == 0 {
            let empty = RasterData::U8(Vec::new());
            let (out, written) = callback_error.restore(
                py.detach_result(|| match src_nodata.as_deref() {
                    Some(nd) => self.inner.warp_bands_with_progress(
                        region,
                        window,
                        &empty,
                        None,
                        nd,
                        init,
                        padded_scale,
                        cancel.as_ref(),
                        progress_cb.as_ref(),
                    ),
                    None => self.inner.warp_with_progress(
                        region,
                        window,
                        &empty,
                        None,
                        init,
                        padded_scale,
                        cancel.as_ref(),
                        progress_cb.as_ref(),
                    ),
                })
                .py(),
            )?;
            return region_arrays(py, region, out_bands, out, written);
        }
        let (x, y, w, h) = window;
        let win = Window::new(x, y, w, h);
        // The window and the per-dataset mask, read with the `Raster` borrowed.
        let read = {
            // Borrowed by a read on another thread: the error a read raises then.
            let mut raster = raster.try_borrow_mut().map_err(|e| read_failed(py, e.into()))?;
            let source = &mut raster.inner;
            let cancel_ref = cancel.as_ref();
            py.detach_value(|| -> Result<(RasterData, Option<Vec<u8>>), WindowWarpError> {
                if let Some(c) = cancel_ref {
                    c.check().map_err(WindowWarpError::Other)?;
                }
                let options = WindowOptions { bands, overview: level };
                let data = source.read_window_with_cancel(win, &options, cancel_ref).map_err(WindowWarpError::Read)?.raster.data;
                if let Some(c) = cancel_ref {
                    c.check().map_err(WindowWarpError::Other)?;
                }
                let mask =
                    if dataset_mask && alpha.is_none() { source.read_mask(win, level).map_err(WindowWarpError::Other)? } else { None };
                Ok((data, mask))
            })?
        };
        let (mut data, mask) = match read {
            Ok(read) => read,
            Err(WindowWarpError::Read(e)) if e.is_resource_refusal() || matches!(e, terrio::Error::Cancelled) => {
                return Err(crate::to_py(e));
            }
            Err(WindowWarpError::Read(e)) => return Err(read_failed(py, crate::to_py(e))),
            Err(WindowWarpError::Other(e)) => return Err(crate::to_py(e)),
        };
        // The validity, the conversion and the warp, with the `Raster` free for other reads.
        let inner = &self.inner;
        let (out, written) = callback_error.restore(
            py.detach_result(|| {
                if let Some(c) = &cancel {
                    c.check()?;
                }
                let mask: Option<Vec<bool>> = match alpha {
                    Some(a) => Some(warp_window::alpha_validity(&data, a - 1, w * h)?),
                    None => mask.map(|m| m.into_iter().map(|v| v != 0).collect()),
                };
                if let Some(t) = work
                    && t != data.data_type()
                {
                    data = warp_window::convert(&data, t)?;
                }
                match src_nodata.as_deref() {
                    Some(nd) => inner.warp_bands_with_progress(
                        region,
                        window,
                        &data,
                        mask.as_deref(),
                        nd,
                        init,
                        padded_scale,
                        cancel.as_ref(),
                        progress_cb.as_ref(),
                    ),
                    None => inner.warp_with_progress(
                        region,
                        window,
                        &data,
                        mask.as_deref(),
                        init,
                        padded_scale,
                        cancel.as_ref(),
                        progress_cb.as_ref(),
                    ),
                }
            })
            .py(),
        )?;
        region_arrays(py, region, out_bands, out, written)
    }
}

/// A warped region as `RegionWarp.warp` and `RegionWarp._warp_from` return it: its pixels
/// `(bands, height, width)` and a bool array `(height, width)` of the pixels warped.
fn region_arrays<'py>(
    py: Python<'py>,
    region: (usize, usize, usize, usize),
    bands: usize,
    out: RasterData,
    written: Vec<bool>,
) -> PyResult<(Bound<'py, PyAny>, Bound<'py, PyAny>)> {
    let (w, h) = (region.2, region.3);
    let arr = crate::raster::to_numpy(py, out, &[bands, h, w])?;
    let written = PyArray1::from_vec(py, written).reshape([h, w])?.into_any();
    Ok((arr, written))
}

/// Where `RegionWarp._warp_from` failed: reading the window, which raises a `RasterioIOError` as
/// `DatasetReader._read_level` raises it, or another step, which raises its own error.
enum WindowWarpError {
    Read(terrio::Error),
    Other(terrio::Error),
}

/// The `RasterioIOError("Read failed: ...")` that `DatasetReader._read_level` raises when a window
/// cannot be read, `cause` (the read's own error) as its cause; preserves `ResourceLimitError`
/// unchanged and returns `cause` itself if `RasterioIOError` cannot be built (`terrio.rio.errors`
/// unavailable).
fn read_failed(py: Python<'_>, cause: PyErr) -> PyErr {
    if let Ok(errors) = py.import("terrio.errors") {
        for name in ["ResourceLimitError", "CancelledError"] {
            if errors.getattr(name).is_ok_and(|class| cause.value(py).is_instance(&class).unwrap_or(false)) {
                return cause;
            }
        }
    }
    let message = format!("Read failed: {}", cause.value(py));
    match py.import("terrio.rio.errors").and_then(|m| m.getattr("RasterioIOError")).and_then(|class| class.call1((message,))) {
        Ok(raised) => {
            let err = PyErr::from_value(raised);
            err.set_cause(py, Some(cause));
            err
        }
        Err(_) => cause,
    }
}

/// Opens an indexed raster catalog lazily. `index` is a GTI/index path or a vector layer;
/// `sources` optionally maps location strings to in-memory rasters for WASM-style use.
#[pyfunction]
#[pyo3(signature = (index, sources=None, *, layer=None, location_field=None, sort_field=None, sort_descending=None, tr=None, te=None, srs=None, bands=None, ot=None, nodata=None, alpha_band=None, cache_size=None, resampling=None))]
#[allow(clippy::too_many_arguments)]
fn open_catalog(
    py: Python<'_>,
    index: &Bound<'_, PyAny>,
    sources: Option<&Bound<'_, PyAny>>,
    layer: Option<String>,
    location_field: Option<String>,
    sort_field: Option<String>,
    sort_descending: Option<bool>,
    tr: Option<(f64, f64)>,
    te: Option<(f64, f64, f64, f64)>,
    srs: Option<&str>,
    bands: Option<usize>,
    ot: Option<&str>,
    nodata: Option<f64>,
    alpha_band: Option<usize>,
    cache_size: Option<usize>,
    resampling: Option<&str>,
) -> PyResult<PyRaster> {
    let options = terrio::catalog::CatalogOptions {
        layer,
        location_field,
        sort_field,
        sort_descending,
        resolution: tr,
        extent: te,
        srs: srs.map(SpatialRef::parse_literal).transpose().py()?,
        bands,
        data_type: ot.map(terrio::ops::parse_data_type).transpose().py()?,
        nodata,
        alpha_band,
        cache_size,
        resampling: resampling.map(Resampling::parse).transpose().py()?,
    };
    let catalog = if sources.is_none()
        && let Ok(path) = index.extract::<String>()
    {
        py.detach_result(|| terrio::catalog::RasterCatalog::open(&path, options)).py()?
    } else {
        let mut layers = input_layers(py, index, options.layer.clone().map(|name| vec![name]))?;
        if layers.len() != 1 {
            return Err(invalid("an in-memory catalog needs one index layer"));
        }
        let mut rasters = std::collections::HashMap::new();
        if let Some(sources) = sources {
            for item in sources.call_method0("items")?.try_iter()? {
                let (name, value): (String, Bound<'_, PyAny>) = item?.extract()?;
                let input = if let Some(path) = raster_path(&value)? {
                    terrio::catalog::CatalogInput::path(path)
                } else {
                    let mut raster = value.cast::<PyRaster>()?.try_borrow_mut()?;
                    terrio::catalog::CatalogInput::raster(raster.inner.shared())
                };
                rasters.insert(name, input);
            }
        }
        let layer = layers.remove(0);
        py.detach_result(|| terrio::catalog::RasterCatalog::from_sources(layer, rasters, options)).py()?
    };
    Ok(PyRaster { inner: catalog.into_lazy() })
}
