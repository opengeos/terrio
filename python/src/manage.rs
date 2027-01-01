//! Raster creation, overview management and in-place update bindings.
use crate::ops::raster_path;
use crate::raster::PyRaster;
use crate::{PyResultExt, invalid, with_warnings};
use pyo3::prelude::*;
use terrio::ops::{Resampling, create, edit, overview, update};

pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(create_raster, m)?)?;
    m.add_function(wrap_pyfunction!(edit_raster, m)?)?;
    m.add_function(wrap_pyfunction!(move_raster, m)?)?;
    m.add_function(wrap_pyfunction!(add_overviews, m)?)?;
    m.add_function(wrap_pyfunction!(delete_overviews, m)?)?;
    m.add_function(wrap_pyfunction!(refresh_overviews, m)?)?;
    m.add_function(wrap_pyfunction!(update_raster, m)?)?;
    m.add_function(wrap_pyfunction!(validate_cog, m)?)?;
    m.add_function(wrap_pyfunction!(create_stac_pointcloud, m)?)?;
    m.add_function(wrap_pyfunction!(create_stac_raster, m)?)?;
    m.add_function(wrap_pyfunction!(validate_stac, m)?)?;
    Ok(())
}

/// Validates a Cloud Optimized GeoTIFF with rio-cogeo's `cog_validate` checks, read from the
/// file's structure without GDAL: the full-resolution image and overviews tiled (above 512
/// pixels), overviews sorted by decimation, the image directories first (the main one within 300
/// bytes) and the image data after them, from the smallest overview to the full resolution.
///
/// The default profile retains rio-cogeo's results and diagnostic messages.
///
/// Args:
///     path: A local path (`str` or `os.PathLike`), HTTP(S) URL or S3 URI (read with range
///         requests), or uploaded TIFF bytes. Bytes cannot include external sidecars.
///     strict: Treat warnings as errors.
///     profile: "rio-cogeo" (the default) or "gdal" for GDAL 3.13 structural rules.
///     full_check: With profile="gdal", inspect every block's structural promises.
///         Malformed XML or GDAL metadata exceeding 4 MiB raises an exception instead of returning a verdict.
///         None enables full checks for local paths and bytes, and disables them for URLs.
///
/// Returns:
///     tuple[bool, list[str], list[str]]: Whether the file is a valid COG, the errors and the
///     warnings, as `rio_cogeo.cog_validate`.
///
/// Raises:
///     TerrioError: If the file cannot be read.
#[pyfunction]
#[pyo3(signature = (path, *, strict=false, profile="rio-cogeo", full_check=None))]
fn validate_cog(
    py: Python<'_>,
    path: &Bound<'_, PyAny>,
    strict: bool,
    profile: &str,
    full_check: Option<bool>,
) -> PyResult<(bool, Vec<String>, Vec<String>)> {
    let options = terrio::CogValidationOptions {
        strict,
        full_check,
        profile: match profile {
            "rio-cogeo" => terrio::CogValidationProfile::RioCogeo,
            "gdal" => terrio::CogValidationProfile::Gdal,
            _ => return Err(invalid("profile must be rio-cogeo or gdal")),
        },
    };
    let v = if let Ok(bytes) = path.cast::<pyo3::types::PyBytes>() {
        let bytes = bytes.as_bytes();
        with_warnings(py, || terrio::validate_cog_bytes(bytes, &options))?
    } else {
        let path = raster_path(path)?.ok_or_else(|| invalid("validate_cog takes a path or bytes, not a terrio.Raster"))?;
        with_warnings(py, || terrio::validate_cog_with_options(&path, &options))?
    };
    Ok((v.is_valid, v.errors, v.warnings))
}

#[allow(clippy::too_many_arguments)]
fn stac_options<'py>(
    py: Python<'py>,
    id: Option<String>,
    datetime: Option<String>,
    start_datetime: Option<String>,
    end_datetime: Option<String>,
    collection: Option<String>,
    collection_url: Option<String>,
    properties: Option<&Bound<'py, pyo3::types::PyDict>>,
    a_srs: Option<&str>,
    with_proj: bool,
    extensions: Option<Vec<String>>,
    asset_name: &str,
    asset_href: Option<String>,
    asset_media_type: Option<String>,
    asset_roles: Option<Vec<String>>,
    stats: &str,
    densify_geom: usize,
    geom_precision: Option<u8>,
) -> PyResult<terrio::stac_item::StacItemOptions> {
    let properties = match properties {
        Some(p) => serde_json::from_str(&py.import("json")?.call_method1("dumps", (p,))?.extract::<String>()?)
            .map_err(|e| invalid(e.to_string()))?,
        None => serde_json::Map::new(),
    };
    Ok(terrio::stac_item::StacItemOptions {
        id,
        datetime,
        start_datetime,
        end_datetime,
        collection,
        collection_url,
        properties,
        assign_srs: crate::ops::srs(a_srs)?,
        projection: with_proj,
        extensions: extensions.unwrap_or_default(),
        asset_name: asset_name.into(),
        asset_href,
        asset_media_type,
        asset_roles: asset_roles.unwrap_or_else(|| vec!["data".into()]),
        statistics: stats.parse().map_err(crate::to_py)?,
        densify: densify_geom,
        precision: geom_precision,
        ..Default::default()
    })
}

/// The item of `src`, or the ItemCollection of a list of them, written to `dst` when it is given. The
/// datasets of a list that fail are warnings, unless all do.
#[allow(clippy::too_many_arguments)]
fn stac_items<'py>(
    py: Python<'py>,
    src: &Bound<'py, PyAny>,
    dst: Option<std::path::PathBuf>,
    format: Option<&str>,
    dataset: terrio::stac_items::StacDataset,
    jobs: Option<std::num::NonZeroUsize>,
    asset_base_url: Option<&str>,
    options: &terrio::stac_item::StacItemOptions,
) -> PyResult<Bound<'py, PyAny>> {
    use pyo3::types::{PyBytes, PySequence, PyString};
    use terrio::stac_items as si;
    let several = src.cast::<PySequence>().is_ok() && !src.is_instance_of::<PyString>() && !src.is_instance_of::<PyBytes>();
    let paths: Vec<std::path::PathBuf> = if several { src.extract()? } else { vec![src.extract()?] };
    let inputs = paths
        .into_iter()
        .map(|p| p.into_os_string().into_string().map_err(|_| invalid("src is not valid Unicode")))
        .collect::<PyResult<Vec<String>>>()?;
    let dst = dst.map(|p| p.into_os_string().into_string().map_err(|_| invalid("dst is not valid Unicode"))).transpose()?;
    if format.is_some() && dst.is_none() {
        return Err(invalid("format is that of dst: give dst"));
    }
    let format = format.map(str::parse).transpose().map_err(crate::to_py)?;
    let document = with_warnings(py, || {
        let batch = si::StacBatch { jobs, asset_base_url, progress: None };
        let mut made = match &dst {
            Some(dst) => {
                let format = format.map_or_else(|| si::StacItemsFormat::from_output(dst, several), Ok)?;
                si::write_stac_items(&inputs, dst, dataset, Some(format), true, &batch, options)?
            }
            None => si::create_stac_items(&inputs, dataset, &batch, options)?,
        };
        if made.items.is_empty() {
            return Err(made.failures.swap_remove(0).error);
        }
        Ok(made)
    })?;
    let failed = document
        .failures
        .iter()
        .map(|f| format!("STAC: no item was created of '{}': {}", terrio::vsi::redact_diagnostic_location(&f.input), f.error));
    crate::issue_warnings(py, failed.collect())?;
    // As in the file.
    let collection = several || format == Some(si::StacItemsFormat::GeoJson);
    let document = if collection { document.into_collection() } else { document.items.into_iter().next().unwrap_or_default() };
    py.import("json")?.call_method1("loads", (document.to_string(),))
}

/// Creates the STAC 1.1 Item of a point cloud (LAS, LAZ, COPC, EPT, PLY or E57): its footprint in
/// longitude and latitude, and its date. Only the header is read, unless `with_pointcloud` asks for
/// statistics.
///
/// Args:
///     src: The path or URL of a point cloud, or a list of them.
///     dst: A local file or folder to write to (replaced if it exists). A local `src` path is then
///         linked relative to it. Its name gives the format: `.json` or `.geojson` (an
///         ItemCollection for a list), `.ndjson`, `.parquet` (STAC GeoParquet), or a folder, existing
///         or ending with `/`, for a file per item.
///     format: The format of `dst` instead: `"item"`, `"geojson"`, `"ndjson"`, `"parquet"` or
///         `"folder"`.
///     jobs: How many of a list are read at once. By default up to 8, or for the statistics of point
///         clouds one per core (E57 files, which are held in memory, one at a time).
///     id: The item's id. By default, the file name without its extension.
///     datetime: The acquisition time as text: a date-time, a date or `START/END`; UTC without an
///         offset. By default, the GPS times of the points (from a COPC header or the statistics), else the
///         header's creation date.
///     start_datetime: The start of the interval the data were acquired in, given with
///         `end_datetime`. `datetime` is then one time that stands for it, by default null.
///     end_datetime: The end of that interval. A date is its midnight, at which the day starts.
///     collection: The id of the item's collection.
///     collection_url: The href of the collection's link (by default, its id).
///     properties: Further properties of the item.
///     a_srs: The CRS of the coordinates, in place of the file's (when it has none or a wrong one).
///         Nothing is reprojected.
///     with_proj: Add the projection extension: the CRS, and the grid or bounds in it.
///     with_pointcloud: Add the pointcloud extension: the point count, the dimensions and their
///         statistics.
///     with_classification: Add the classification extension: the number of points of each class, for
///         which every point is read.
///     extensions: Schema URLs of further extensions.
///     asset_name: The key of the dataset's asset.
///     asset_href: The asset's href.
///     asset_base_url: The URL of the folder the datasets are, or will be, published in, which each
///         asset's href is made of with its file name, such as for local copies.
///     asset_media_type: The asset's media type (by default, the format's).
///     asset_roles: The asset's roles (by default, `["data"]`).
///     stats: With `with_pointcloud`, the statistics of each dimension: `"exact"`, from every point,
///         or `"none"`.
///     densify_geom: Points added along each edge of the footprint.
///     geom_precision: Decimals to round the footprint's coordinates to.
///
/// Returns:
///     dict: The item, or for a list or the format `"geojson"` the ItemCollection of its items. A
///         dataset of a list that cannot be described is left out with a warning.
///
/// Raises:
///     TerrioError: If the dataset cannot be read, or has no time and none is given.
#[pyfunction]
#[pyo3(signature = (src, dst=None, *, format=None, jobs=None, id=None, datetime=None, start_datetime=None, end_datetime=None, collection=None, collection_url=None, properties=None, a_srs=None, with_proj=false, with_pointcloud=false, with_classification=false, extensions=None, asset_name="data", asset_href=None, asset_base_url=None, asset_media_type=None, asset_roles=None, stats="exact", densify_geom=0, geom_precision=None))]
#[allow(clippy::too_many_arguments)]
fn create_stac_pointcloud<'py>(
    py: Python<'py>,
    src: &Bound<'py, PyAny>,
    dst: Option<std::path::PathBuf>,
    format: Option<&str>,
    jobs: Option<std::num::NonZeroUsize>,
    id: Option<String>,
    datetime: Option<String>,
    start_datetime: Option<String>,
    end_datetime: Option<String>,
    collection: Option<String>,
    collection_url: Option<String>,
    properties: Option<&Bound<'py, pyo3::types::PyDict>>,
    a_srs: Option<&str>,
    with_proj: bool,
    with_pointcloud: bool,
    with_classification: bool,
    extensions: Option<Vec<String>>,
    asset_name: &str,
    asset_href: Option<String>,
    asset_base_url: Option<&str>,
    asset_media_type: Option<String>,
    asset_roles: Option<Vec<String>>,
    stats: &str,
    densify_geom: usize,
    geom_precision: Option<u8>,
) -> PyResult<Bound<'py, PyAny>> {
    let mut options = stac_options(
        py,
        id,
        datetime,
        start_datetime,
        end_datetime,
        collection,
        collection_url,
        properties,
        a_srs,
        with_proj,
        extensions,
        asset_name,
        asset_href,
        asset_media_type,
        asset_roles,
        stats,
        densify_geom,
        geom_precision,
    )?;
    options.pointcloud = with_pointcloud;
    options.classification = with_classification;
    stac_items(py, src, dst, format, terrio::stac_items::StacDataset::PointCloud, jobs, asset_base_url, &options)
}

/// Creates the STAC 1.1 Item of a raster, as `rio stac` does: its footprint in longitude and
/// latitude, its date and its bands. With `stats="none"`, only the header is read.
///
/// Args:
///     src: The path or URL of a raster, a list of them, or an open `terrio.Raster`, which needs `id`
///         and `asset_href`.
///     dst: A local file or folder to write to (replaced if it exists). A local `src` path is then
///         linked relative to it. Its name gives the format: `.json` or `.geojson` (an
///         ItemCollection for a list), `.ndjson`, `.parquet` (STAC GeoParquet), or a folder, existing
///         or ending with `/`, for a file per item.
///     format: The format of `dst` instead: `"item"`, `"geojson"`, `"ndjson"`, `"parquet"` or
///         `"folder"`.
///     jobs: How many of a list are read at once. By default up to 8, or for the statistics of point
///         clouds one per core (E57 files, which are held in memory, one at a time).
///     id: The item's id. By default, the file name without its extension.
///     datetime: The acquisition time as text: a date-time, a date or `START/END`; UTC without an
///         offset. By default, the raster's `ACQUISITIONDATETIME` or `TIFFTAG_DATETIME`.
///     start_datetime: The start of the interval the data were acquired in, given with
///         `end_datetime`. `datetime` is then one time that stands for it, by default null.
///     end_datetime: The end of that interval. A date is its midnight, at which the day starts.
///     collection: The id of the item's collection.
///     collection_url: The href of the collection's link (by default, its id).
///     properties: Further properties of the item.
///     a_srs: The CRS of the coordinates, in place of the file's (when it has none or a wrong one).
///         Nothing is reprojected.
///     with_proj: Add the projection extension: the CRS, and the grid or bounds in it.
///     with_raster: Add the raster extension: the bands' scale, offset and sampling.
///     with_eo: Add the EO extension: the bands' common names and the cloud cover.
///     extensions: Schema URLs of further extensions.
///     asset_name: The key of the dataset's asset.
///     asset_href: The asset's href.
///     asset_base_url: The URL of the folder the datasets are, or will be, published in, which each
///         asset's href is made of with its file name, such as for local copies.
///     asset_media_type: The asset's media type (by default, the format's).
///     asset_roles: The asset's roles (by default, `["data"]`).
///     stats: The statistics of each band: `"exact"`, from every pixel (best for elevations);
///         `"sample"`, from a small overview or some blocks (enough for imagery); or `"none"`.
///     densify_geom: Points added along each edge of the footprint.
///     geom_precision: Decimals to round the footprint's coordinates to.
///
/// Returns:
///     dict: The item, or for a list or the format `"geojson"` the ItemCollection of its items. A
///         dataset of a list that cannot be described is left out with a warning.
///
/// Raises:
///     TerrioError: If the dataset cannot be read, or has no time and none is given.
#[pyfunction]
#[pyo3(signature = (src, dst=None, *, format=None, jobs=None, id=None, datetime=None, start_datetime=None, end_datetime=None, collection=None, collection_url=None, properties=None, a_srs=None, with_proj=false, with_raster=false, with_eo=false, extensions=None, asset_name="data", asset_href=None, asset_base_url=None, asset_media_type=None, asset_roles=None, stats="exact", densify_geom=0, geom_precision=None))]
#[allow(clippy::too_many_arguments)]
fn create_stac_raster<'py>(
    py: Python<'py>,
    src: &Bound<'py, PyAny>,
    dst: Option<std::path::PathBuf>,
    format: Option<&str>,
    jobs: Option<std::num::NonZeroUsize>,
    id: Option<String>,
    datetime: Option<String>,
    start_datetime: Option<String>,
    end_datetime: Option<String>,
    collection: Option<String>,
    collection_url: Option<String>,
    properties: Option<&Bound<'py, pyo3::types::PyDict>>,
    a_srs: Option<&str>,
    with_proj: bool,
    with_raster: bool,
    with_eo: bool,
    extensions: Option<Vec<String>>,
    asset_name: &str,
    asset_href: Option<String>,
    asset_base_url: Option<&str>,
    asset_media_type: Option<String>,
    asset_roles: Option<Vec<String>>,
    stats: &str,
    densify_geom: usize,
    geom_precision: Option<u8>,
) -> PyResult<Bound<'py, PyAny>> {
    let mut options = stac_options(
        py,
        id,
        datetime,
        start_datetime,
        end_datetime,
        collection,
        collection_url,
        properties,
        a_srs,
        with_proj,
        extensions,
        asset_name,
        asset_href,
        asset_media_type,
        asset_roles,
        stats,
        densify_geom,
        geom_precision,
    )?;
    options.raster = with_raster;
    options.eo = with_eo;
    if let Ok(raster) = src.cast::<PyRaster>() {
        if format.is_some() || asset_base_url.is_some() {
            return Err(invalid("format and asset_base_url are for paths, not a terrio.Raster"));
        }
        if dst.is_some() {
            return Err(invalid("writing a STAC item to dst needs the path of the raster, not a terrio.Raster"));
        }
        let mut raster = raster.borrow_mut().inner.shared();
        let item = with_warnings(py, || terrio::stac_item::stac_item(&mut raster, "", &options))?;
        return py.import("json")?.call_method1("loads", (item.to_string(),));
    }
    stac_items(py, src, dst, format, terrio::stac_items::StacDataset::Raster, jobs, asset_base_url, &options)
}

/// Validates a STAC item, collection or catalog, or a list of them such as API search results,
/// against the JSON Schemas of its STAC version and of each extension it declares.
///
/// Args:
///     src: The path or URL of a STAC document (JSON, or items as newline-delimited JSON or STAC
///         GeoParquet), or the document as a dict, such as the item that `create_stac_raster` returns.
///     check_links: Also check that the assets and links exist, reading one byte of each remote
///         file. The relative ones of a dict are looked for in the current directory.
///     download_schemas: Download the schemas that are not part of terrio, from the URLs that the
///         document and its schemas name. Without it nothing is requested for them, and a document
///         that declares one is not valid: an error names the schema that was not checked.
///
/// Returns:
///     dict: `valid`, `type`, `count` (the documents of a list), `errors` and `warnings` (each a
///         dict of `id`, `path`, `message` and `schema`), `schemas` and `links_checked`.
///
/// Raises:
///     TerrioError: If the document cannot be read, or its `type` is not that of an item, collection,
///         catalog or list of them. An invalid one does not raise.
///     UnsupportedError: If terrio was built without the `stac-validate` feature, which is off by
///         default.
#[pyfunction]
#[pyo3(signature = (src, *, check_links=false, download_schemas=false))]
fn validate_stac<'py>(py: Python<'py>, src: &Bound<'py, PyAny>, check_links: bool, download_schemas: bool) -> PyResult<Bound<'py, PyAny>> {
    #[cfg(not(feature = "stac-validate"))]
    {
        let _ = (py, src, check_links, download_schemas);
        Err(crate::to_py(terrio::Error::Unsupported("built without the `stac-validate` feature".into())))
    }
    #[cfg(feature = "stac-validate")]
    {
        use terrio::stac_validate as sv;
        let options = sv::StacValidationOptions { check_links, download_schemas, ..Default::default() };
        let report = if src.is_instance_of::<pyo3::types::PyDict>() {
            let text: String = py.import("json")?.call_method1("dumps", (src,))?.extract()?;
            let document = serde_json::from_str(&text).map_err(|e| invalid(e.to_string()))?;
            with_warnings(py, || sv::validate_stac_document(&document, "", &options))?
        } else {
            let path: std::path::PathBuf = src.extract()?;
            let path = path.to_str().ok_or_else(|| invalid("src is not valid Unicode"))?;
            with_warnings(py, || sv::validate_stac(path, &options))?
        };
        let text = serde_json::to_string(&report).map_err(|e| invalid(e.to_string()))?;
        py.import("json")?.call_method1("loads", (text,))
    }
}

fn source(py: Python<'_>, src: &Bound<'_, PyAny>) -> PyResult<terrio::LazyRaster> {
    match raster_path(src)? {
        Some(path) => with_warnings(py, || terrio::open_raster_lazy(&path)),
        None => Ok(src.cast::<PyRaster>()?.borrow_mut().inner.shared()),
    }
}

/// Creates a filled raster, optionally writing a file a strip at a time.
/// `like` supplies header defaults; explicit options override them. File outputs
/// can copy template overview levels and remain lazy in the returned Raster.
///
/// Args:
///     options: Format-specific creation options, as with `Raster.write(options=...)`.
#[pyfunction]
#[pyo3(signature = (dst=None, *, like=None, size=None, band_count=None, ot=None, crs=None, bbox=None, nodata=None, unset_nodata=false, burn=None, metadata=None, copy_metadata=false, copy_overviews=false, overwrite=false, format=None, compress=None, tile_size=None, bigtiff=false, options=None))]
#[allow(clippy::too_many_arguments)]
fn create_raster(
    py: Python<'_>,
    dst: Option<&str>,
    like: Option<&Bound<'_, PyAny>>,
    size: Option<(usize, usize)>,
    band_count: Option<usize>,
    ot: Option<&str>,
    crs: Option<&str>,
    bbox: Option<[f64; 4]>,
    nodata: Option<f64>,
    unset_nodata: bool,
    burn: Option<Vec<f64>>,
    metadata: Option<std::collections::BTreeMap<String, String>>,
    copy_metadata: bool,
    copy_overviews: bool,
    overwrite: bool,
    format: Option<&str>,
    compress: Option<String>,
    tile_size: Option<u32>,
    bigtiff: bool,
    options: Option<std::collections::BTreeMap<String, String>>,
) -> PyResult<PyRaster> {
    if dst.is_none()
        && (copy_overviews || overwrite || format.is_some() || compress.is_some() || tile_size.is_some() || bigtiff || options.is_some())
    {
        return Err(invalid("file-output options require dst"));
    }
    let template = like.map(|src| source(py, src)).transpose()?;
    let o = create::CreateOptions {
        size,
        band_count,
        data_type: ot.map(terrio::ops::parse_data_type).transpose().py()?,
        crs: crs.map(terrio::crs::SpatialRef::parse_literal).transpose().py()?,
        bbox,
        nodata,
        unset_nodata,
        burn: burn.unwrap_or_default(),
        metadata: metadata.unwrap_or_default().into_iter().collect(),
        copy_metadata,
        copy_overviews,
        overwrite,
    };
    if let Some(path) = dst {
        let write = crate::raster::write_options_with_creation(format, compress, tile_size, bigtiff, options)?;
        with_warnings(py, || create::create_raster_file_from_template(path, template.as_ref(), &o, &write))?;
        return Ok(PyRaster { inner: with_warnings(py, || terrio::open_raster_lazy(path))? });
    }
    Ok(PyRaster::from_dataset(with_warnings(py, || create::create_raster(template.as_ref(), &o))?))
}

/// Adds internal or external GeoTIFF overview levels. Returns their pixel sizes.
///
/// `progress`, when given, is called with the fraction done, a float from 0 to 1 that never
/// decreases (1 once every overview is computed and encoded, before the file is published).
/// A falsy return value other than `None` cancels, as in GDAL: `terrio.errors.CancelledError`
/// is raised and no file is changed. An exception it raises cancels too, and is raised again.
#[pyfunction]
#[pyo3(signature = (path, levels=None, *, min_size=256, resampling="nearest", external=false, compression=None, ignore_cog_layout_break=false, progress=None))]
#[allow(clippy::too_many_arguments)]
fn add_overviews(
    py: Python<'_>,
    path: &str,
    levels: Option<Vec<usize>>,
    min_size: usize,
    resampling: &str,
    external: bool,
    compression: Option<String>,
    ignore_cog_layout_break: bool,
    progress: Option<Py<PyAny>>,
) -> PyResult<Vec<(usize, usize)>> {
    let o = overview::OverviewOptions {
        levels: levels.unwrap_or_default(),
        min_size,
        resampling: Resampling::parse(resampling).py()?,
        external,
        compression,
        ignore_cog_layout_break,
    };
    let Some(progress) = progress else {
        return with_warnings(py, || overview::add_overviews(path, &o));
    };
    // The exception the callback raised, raised again in place of the cancellation.
    let mut raised: Option<PyErr> = None;
    let out = with_warnings(py, || {
        overview::add_overviews_with_progress(path, &o, &mut |fraction| {
            Python::attach(|py| {
                let go_on = progress.call1(py, (fraction,)).and_then(|v| {
                    let v = v.into_bound(py);
                    Ok(v.is_none() || v.is_truthy()?)
                });
                go_on.unwrap_or_else(|e| {
                    raised = Some(e);
                    false
                })
            })
        })
    });
    match raised {
        Some(e) => Err(e),
        None => out,
    }
}

/// Deletes internal overview links or a validated external overview sidecar.
#[pyfunction]
#[pyo3(signature = (path, *, external=false, ignore_cog_layout_break=false))]
fn delete_overviews(py: Python<'_>, path: &str, external: bool, ignore_cog_layout_break: bool) -> PyResult<()> {
    with_warnings(py, || overview::delete_overviews(path, &overview::DeleteOptions { external, ignore_cog_layout_break }))
}

/// Refreshes existing overview levels, optionally over bounding boxes or template extents.
#[pyfunction]
#[pyo3(signature = (path, levels=None, *, resampling=None, bbox=None, like=None, external=false, ignore_cog_layout_break=false))]
#[allow(clippy::too_many_arguments)]
fn refresh_overviews(
    py: Python<'_>,
    path: &str,
    levels: Option<Vec<usize>>,
    resampling: Option<&str>,
    bbox: Option<Vec<[f64; 4]>>,
    like: Option<Vec<String>>,
    external: bool,
    ignore_cog_layout_break: bool,
) -> PyResult<Vec<(usize, usize)>> {
    let mut o = overview::RefreshOptions {
        levels: levels.unwrap_or_default(),
        resampling: resampling.map(Resampling::parse).transpose().py()?,
        bbox: bbox.unwrap_or_default(),
        external,
        ignore_cog_layout_break,
    };
    with_warnings(py, || {
        if let Some(like) = like {
            o.bbox.extend(overview::like_bounds(path, &like)?);
        }
        overview::refresh_overviews(path, &o)
    })
}

/// Warps valid source samples into an existing local GeoTIFF and refreshes its overviews.
/// Returns the affected pixel window or None when no values were updated.
#[pyfunction]
#[pyo3(signature = (src, dst, *, resampling="nearest", geometry=None, geometry_crs=None, no_update_overviews=false, error_threshold=None, ignore_cog_layout_break=false))]
#[allow(clippy::too_many_arguments)]
fn update_raster(
    py: Python<'_>,
    src: &Bound<'_, PyAny>,
    dst: &str,
    resampling: &str,
    geometry: Option<&Bound<'_, PyAny>>,
    geometry_crs: Option<&str>,
    no_update_overviews: bool,
    error_threshold: Option<f64>,
    ignore_cog_layout_break: bool,
) -> PyResult<Option<(usize, usize, usize, usize)>> {
    if geometry.is_none() && geometry_crs.is_some() {
        return Err(invalid("geometry_crs requires geometry"));
    }
    let crs = geometry_crs.map(terrio::crs::SpatialRef::parse_literal).transpose().py()?;
    let options = update::UpdateOptions {
        resampling: Resampling::parse(resampling).py()?,
        geometry: geometry
            .map(|g| crate::vector::geometry_text(g))
            .transpose()?
            .map(|g| update::parse_geometry(&g, crs))
            .transpose()
            .py()?,
        no_update_overviews,
        error_threshold,
        ignore_cog_layout_break,
    };
    let mut source = source(py, src)?;
    with_warnings(py, || update::update_raster(&mut source, dst, &options).map(|w| w.map(|w| (w.x, w.y, w.width, w.height))))
}

/// Edits GeoTIFF georeferencing, nodata and metadata in place without resampling.
#[pyfunction]
#[pyo3(signature = (path, *, crs=None, unset_crs=false, geotransform=None, bbox=None, gcps=None, nodata=None, unset_nodata=false, metadata=None, unset_metadata=None, unset_all_metadata=false, stats=false, approx_stats=false, unset_stats=false, histogram=false, ignore_cog_layout_break=false))]
#[allow(clippy::too_many_arguments)]
fn edit_raster(
    py: Python<'_>,
    path: &str,
    crs: Option<&str>,
    unset_crs: bool,
    geotransform: Option<[f64; 6]>,
    bbox: Option<[f64; 4]>,
    gcps: Option<Vec<crate::raster::GcpTuple>>,
    nodata: Option<f64>,
    unset_nodata: bool,
    metadata: Option<std::collections::BTreeMap<String, String>>,
    unset_metadata: Option<Vec<String>>,
    unset_all_metadata: bool,
    stats: bool,
    approx_stats: bool,
    unset_stats: bool,
    histogram: bool,
    ignore_cog_layout_break: bool,
) -> PyResult<()> {
    let options = edit::EditOptions {
        crs: crs.map(terrio::crs::SpatialRef::parse_literal).transpose().py()?,
        unset_crs,
        geo_transform: geotransform,
        bbox,
        gcps: crate::raster::parse_gcps(gcps),
        nodata,
        unset_nodata,
        metadata: metadata.unwrap_or_default().into_iter().collect(),
        unset_metadata: unset_metadata.unwrap_or_default(),
        unset_all_metadata,
        stats,
        approx_stats,
        unset_stats,
        histogram,
        ignore_cog_layout_break,
    };
    with_warnings(py, || edit::edit_raster(path, &options))
}

/// Reports or changes GeoTIFF georeferencing in another CRS without resampling.
#[pyfunction]
#[pyo3(signature = (path, t_srs, *, s_srs=None, error_threshold=None, ignore_cog_layout_break=false))]
fn move_raster(
    py: Python<'_>,
    path: &str,
    t_srs: &str,
    s_srs: Option<&str>,
    error_threshold: Option<f64>,
    ignore_cog_layout_break: bool,
) -> PyResult<Py<PyAny>> {
    let options = edit::MoveOptions {
        t_srs: terrio::crs::SpatialRef::parse_literal(t_srs).py()?,
        s_srs: s_srs.map(terrio::crs::SpatialRef::parse_literal).transpose().py()?,
        error_threshold,
        ignore_cog_layout_break,
    };
    let report = with_warnings(py, || edit::move_raster(path, &options))?;
    let result = pyo3::types::PyDict::new(py);
    result.set_item("geotransform", report.geo_transform)?;
    result.set_item("corners", report.corners)?;
    result.set_item("errors", report.errors)?;
    result.set_item("max_error", report.max_error)?;
    result.set_item("updated", report.updated)?;
    Ok(result.into_any().unbind())
}
