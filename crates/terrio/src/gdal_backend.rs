//! The optional GDAL backend (the `gdal` cargo feature): opens anything GDAL can when terrio has
//! no driver for it, and writes rasters with GDAL's drivers.
//!
//! This is the only part of terrio that needs a C library. It is off by default; with the
//! feature enabled, GDAL (3.4 or later) must be installed where `pkg-config` (or `GDAL_HOME`)
//! finds it.
//!
//! Datasets GDAL opens are converted into terrio's data model, so everything else (operations,
//! writing, `info`) works on them unchanged:
//!
//! - rasters become a [`RasterDataset`] read into memory: every band, with the geotransform, the
//!   CRS, the nodata value of the first band, and the dataset's metadata (subdatasets included);
//! - vector layers become [`crate::vector::Layer`]s, with their schema, geometries (curves
//!   linearized) and CRS.
//!
//! The other way, [`write_raster`] and [`write_vector`] write terrio's rasters and vector layers
//! with any GDAL driver that creates datasets (ERDAS Imagine, NITF, KEA; DXF, MapInfo, ESRI File
//! Geodatabases with `OpenFileGDB`, GML, SQLite...), and [`open_bytes`], [`write_raster_bytes`] and
//! [`write_vector_bytes`] do the same in memory, through GDAL's `/vsimem/` file system, for
//! [`crate::memory`].
//!
//! [`crate::open`], [`crate::open_raster`], [`crate::open_vector`] and [`crate::list_layers`]
//! fall back to GDAL when terrio's own drivers cannot open a path, and use GDAL directly for paths
//! starting with [`PREFIX`] (`GDAL:`). GDAL's own dataset names work too, such as
//! `HDF5:"file.h5"://group/dataset` or `HDF4_SDS:UNKNOWN:"file.hdf":0`. Remote paths are handed
//! to GDAL's virtual file systems (`/vsicurl/`, `/vsis3/`, `/vsizip/`).
//!
//! ```no_run
//! # #[cfg(feature = "gdal")] {
//! // A GRIB2 file: terrio has no GRIB driver, so GDAL reads it.
//! let grib = terrio::open_raster("forecast.grib2")?;
//! // Force GDAL even for a format terrio reads itself.
//! let tif = terrio::open_raster("GDAL:dem.tif")?;
//! // Write a format terrio cannot write, with GDAL's driver of that name.
//! terrio::gdal_backend::write_raster(&tif, "dem.ntf", "NITF", &[])?;
//! // Vector layers too: an ESRI File Geodatabase, with GDAL's OpenFileGDB driver.
//! let roads = terrio::open_vector("roads.gpkg", &Default::default())?;
//! terrio::gdal_backend::write_vector(&roads.layers, "roads.gdb", "OpenFileGDB", &[], &[])?;
//! # }
//! # Ok::<(), terrio::Error>(())
//! ```

use crate::dataset::{VectorDataset, VectorOpenOptions, finish_vector};
use crate::drivers::common;
use crate::formats::{RasterDriver, VectorDriver};
use crate::ops::vector_schema::{OgrFieldSubType, OgrFieldType, OgrType};
use crate::raster::RasterData;
use crate::vector::{Feature, FieldDef, FieldType, FieldValue, Geometry, GeometryType, Layer};
use crate::vfs::Location;
use crate::{Dataset, Error, RasterDataset, Result};
use gdal::raster::GdalDataType;
use gdal::vector::{FieldValue as GdalValue, LayerAccess, LayerCaps, OGRFieldType, OGRwkbGeometryType};
use gdal::{Dataset as GdalDataset, DatasetOptions, DriverManager, GdalOpenFlags, Metadata};

/// The prefix that sends a path to GDAL rather than terrio's own drivers: `GDAL:file.hdf`.
pub const PREFIX: &str = "GDAL:";

/// The version of the GDAL library terrio is linked with, such as `3.12.2`.
pub fn gdal_version() -> String {
    gdal::version_info("RELEASE_NAME")
}

/// Whether the linked GDAL has a driver with this short name (`HFA`, `NITF`, `GRIB`).
pub fn has_driver(name: &str) -> bool {
    DriverManager::get_driver_by_name(name).is_ok()
}

/// The path without its [`PREFIX`], when it has one (case-insensitive).
pub fn strip_prefix(path: &str) -> Option<&str> {
    path.get(..PREFIX.len()).filter(|p| p.eq_ignore_ascii_case(PREFIX)).map(|_| &path[PREFIX.len()..])
}

/// Opens a dataset with GDAL: its rasters when it has any (or its first subdataset), otherwise
/// its vector layers.
pub fn open(path: &str) -> Result<Dataset> {
    open_with(path, &VectorOpenOptions::default())
}

/// [`open`], with options for vector datasets.
pub(crate) fn open_with(path: &str, options: &VectorOpenOptions) -> Result<Dataset> {
    let _quiet = Quiet::new();
    let open_opts = vector_open_options(options)?;
    let open_opt_refs: Vec<&str> = open_opts.iter().map(String::as_str).collect();
    let ds = gdal_open_with(path, GdalOpenFlags::GDAL_OF_RASTER | GdalOpenFlags::GDAL_OF_VECTOR, &open_opt_refs)?;
    if ds.raster_count() > 0 || !subdatasets_of(&ds).is_empty() {
        return raster_from(&ds, path).map(Dataset::Raster);
    }
    vector_from(ds, path, options).map(Dataset::Vector)
}

/// Opens a raster with GDAL. A container of subdatasets without bands of its own (HDF4, HDF5,
/// netCDF) opens its first subdataset; the others are listed in the raster's metadata as
/// `SUBDATASET_N_NAME`, as GDAL lists them, and open by those names.
pub fn open_raster(path: &str) -> Result<RasterDataset> {
    let _quiet = Quiet::new();
    let ds = gdal_open(path, GdalOpenFlags::GDAL_OF_RASTER)?;
    raster_from(&ds, path)
}

/// Opens the vector layers of a dataset with GDAL. `options.layers` selects layers by name, and
/// `options.spatial_filter` is applied as GDAL's spatial filter.
pub fn open_vector(path: &str, options: &VectorOpenOptions) -> Result<VectorDataset> {
    let _quiet = Quiet::new();
    let open_opts = vector_open_options(options)?;
    let open_opt_refs: Vec<&str> = open_opts.iter().map(String::as_str).collect();
    let ds = gdal_open_with(path, GdalOpenFlags::GDAL_OF_VECTOR, &open_opt_refs)?;
    vector_from(ds, path, options)
}

/// The names of a vector dataset's layers, as GDAL lists them.
pub fn list_layers(path: &str) -> Result<Vec<String>> {
    let _quiet = Quiet::new();
    let ds = gdal_open(path, GdalOpenFlags::GDAL_OF_VECTOR)?;
    Ok(ds.layers().map(|l| l.name()).collect())
}

/// The subdatasets of a dataset, as `(name, description)` pairs: the names open with
/// [`open_raster`] (or [`crate::open_raster`]).
pub fn subdatasets(path: &str) -> Result<Vec<(String, String)>> {
    let _quiet = Quiet::new();
    let ds = gdal_open(path, GdalOpenFlags::GDAL_OF_RASTER)?;
    Ok(subdatasets_of(&ds))
}

/// Writes a raster with the GDAL driver of this short name (`HFA`, `NITF`, `GRIB`, `KEA`...),
/// with GDAL creation options (`KEY`, `VALUE`). The nodata value is declared when the dataset has
/// one. Drivers that can only copy datasets (`CreateCopy`) work too: the raster goes through an
/// in-memory GDAL dataset.
pub fn write_raster(ds: &RasterDataset, path: &str, driver: &str, creation_options: &[(String, String)]) -> Result<()> {
    write_raster_gt(&ds.raster, ds.nodata(), ds.complex, ds.affine, path, driver, creation_options)
}

/// GDAL's complex type of a part type: `CInt16` for `Int16` parts...
fn complex_type(t: crate::raster::DataType) -> Option<gdal_sys::GDALDataType::Type> {
    use gdal_sys::GDALDataType::*;
    Some(match t {
        crate::raster::DataType::I16 => GDT_CInt16,
        crate::raster::DataType::I32 => GDT_CInt32,
        crate::raster::DataType::F32 => GDT_CFloat32,
        crate::raster::DataType::F64 => GDT_CFloat64,
        _ => return None,
    })
}

/// A MEM dataset of complex bands (`CInt16`... `CFloat64`) holding a raster's pairs of real and
/// imaginary bands.
fn complex_mem_dataset(r: &crate::raster::Raster) -> Result<GdalDataset> {
    let t = complex_type(r.data_type).ok_or_else(|| Error::Unsupported(format!("complex bands of {:?} parts", r.data_type)))?;
    let bands = r.bands / 2;
    let mem = DriverManager::get_driver_by_name("MEM").map_err(gdal_err)?;
    let too_large = || Error::InvalidArgument("raster too large for GDAL".into());
    let (cols, rows) = (i32::try_from(r.cols).map_err(|_| too_large())?, i32::try_from(r.rows).map_err(|_| too_large())?);
    let n = r.cols * r.rows;
    let size = r.data_type.size_bytes();
    // Each band's values, real and imaginary parts interleaved, in native byte order.
    macro_rules! interleave {
        ($v:ident) => {
            (0..bands)
                .map(|b| {
                    let (re, im) = (&$v[2 * b * n..(2 * b + 1) * n], &$v[(2 * b + 1) * n..(2 * b + 2) * n]);
                    let mut out = Vec::with_capacity(n * 2 * size);
                    for i in 0..n {
                        out.extend_from_slice(&re[i].to_ne_bytes());
                        out.extend_from_slice(&im[i].to_ne_bytes());
                    }
                    out
                })
                .collect::<Vec<Vec<u8>>>()
        };
    }
    let buffers = match &r.data {
        RasterData::I16(v) => interleave!(v),
        RasterData::I32(v) => interleave!(v),
        RasterData::F32(v) => interleave!(v),
        RasterData::F64(v) => interleave!(v),
        _ => return Err(Error::Unsupported(format!("complex bands of {:?} parts", r.data_type))),
    };
    let name = std::ffi::CString::default();
    // SAFETY: the MEM dataset is created with `bands` bands of the complex type and owned by the
    // returned `Dataset`; each RasterIO call writes `cols` x `rows` complex values from a buffer
    // of that many.
    unsafe {
        let h = gdal_sys::GDALCreate(mem.c_driver(), name.as_ptr(), cols, rows, bands as i32, t, std::ptr::null_mut());
        if h.is_null() {
            return Err(Error::InvalidData(format!("GDAL: cannot create a complex MEM dataset: {}", last_error().unwrap_or_default())));
        }
        let ds = GdalDataset::from_c_dataset(h);
        for (b, mut buf) in buffers.into_iter().enumerate() {
            let band = gdal_sys::GDALGetRasterBand(h, b as i32 + 1);
            let e = gdal_sys::GDALRasterIO(
                band,
                gdal_sys::GDALRWFlag::GF_Write,
                0,
                0,
                cols,
                rows,
                buf.as_mut_ptr().cast(),
                cols,
                rows,
                t,
                0,
                0,
            );
            if e != gdal_sys::CPLErr::CE_None {
                return Err(Error::InvalidData(format!("GDAL: {}", last_error().unwrap_or_default())));
            }
        }
        Ok(ds)
    }
}

/// The GDAL read type and stored component type, including Float16 promotion to Float32.
fn complex_read_type(t: gdal_sys::GDALDataType::Type) -> (gdal_sys::GDALDataType::Type, crate::raster::DataType) {
    use gdal_sys::GDALDataType::*;
    if t == GDT_CInt16 {
        (GDT_CInt16, crate::raster::DataType::I16)
    } else if t == GDT_CInt32 {
        (GDT_CInt32, crate::raster::DataType::I32)
    } else if t == GDT_CFloat64 {
        (GDT_CFloat64, crate::raster::DataType::F64)
    } else {
        // CFloat16 too, read as CFloat32.
        (GDT_CFloat32, crate::raster::DataType::F32)
    }
}

/// Reads complex samples in the component type selected by [`complex_read_type`].
fn read_complex(ds: &GdalDataset, t: gdal_sys::GDALDataType::Type, cols: usize, rows: usize, bands: usize) -> Result<RasterData> {
    let (ct, part) = complex_read_type(t);
    let size = part.size_bytes();
    let n = cols * rows;
    let mut raw = vec![0u8; n * 2 * size];
    let mut parts: Vec<u8> = Vec::with_capacity(bands * 2 * n * size);
    for b in 1..=bands {
        let band = ds.rasterband(b).map_err(gdal_err)?;
        // SAFETY: the band handle is valid while `band` lives; the buffer holds `cols` x `rows`
        // complex values of the requested type.
        let e = unsafe {
            gdal_sys::GDALRasterIO(
                band.c_rasterband(),
                gdal_sys::GDALRWFlag::GF_Read,
                0,
                0,
                cols as i32,
                rows as i32,
                raw.as_mut_ptr().cast(),
                cols as i32,
                rows as i32,
                ct,
                0,
                0,
            )
        };
        if e != gdal_sys::CPLErr::CE_None {
            return Err(Error::InvalidData(format!("GDAL: {}", last_error().unwrap_or_default())));
        }
        for offset in [0, size] {
            for i in 0..n {
                let at = i * 2 * size + offset;
                parts.extend_from_slice(&raw[at..at + size]);
            }
        }
    }
    let layout = common::Layout {
        cols,
        rows,
        bands: bands * 2,
        data_type: part,
        little_endian: cfg!(target_endian = "little"),
        interleave: common::Interleave::Bsq,
        offset: 0,
        bottom_up: false,
    };
    common::decode(&parts, &layout)
}

/// Writes a raster with a GDAL driver, declaring `nodata`; pairs of bands as complex bands when
/// `complex`.
pub(crate) fn write_raster_with(
    r: &crate::raster::Raster,
    nodata: Option<f64>,
    complex: bool,
    path: &str,
    driver: &str,
    creation_options: &[(String, String)],
) -> Result<()> {
    write_raster_gt(r, nodata, complex, None, path, driver, creation_options)
}

/// [`write_raster_with`], with a rotated or south-up geotransform in place of the raster's when
/// `affine` is given.
pub(crate) fn write_raster_gt(
    r: &crate::raster::Raster,
    nodata: Option<f64>,
    complex: bool,
    affine: Option<[f64; 6]>,
    path: &str,
    driver: &str,
    creation_options: &[(String, String)],
) -> Result<()> {
    let _quiet = Quiet::new();
    let target =
        DriverManager::get_driver_by_name(driver).map_err(|e| Error::Unsupported(format!("GDAL has no driver '{driver}': {e}")))?;
    if complex {
        let mut mem = complex_mem_dataset(r)?;
        return finish_copy(&mut mem, r, nodata, affine, path, &target, creation_options);
    }
    let mem_driver = DriverManager::get_driver_by_name("MEM").map_err(gdal_err)?;
    macro_rules! create {
        ($t:ty, $v:ident) => {{
            let mem = mem_driver.create_with_band_type::<$t, _>("", r.cols, r.rows, r.bands).map_err(gdal_err)?;
            if let RasterData::$v(values) = &r.data {
                let n = r.cols * r.rows;
                for b in 0..r.bands {
                    let mut band = mem.rasterband(b + 1).map_err(gdal_err)?;
                    let mut buffer = gdal::raster::Buffer::new((r.cols, r.rows), values[b * n..(b + 1) * n].to_vec());
                    band.write((0, 0), (r.cols, r.rows), &mut buffer).map_err(gdal_err)?;
                }
            }
            mem
        }};
    }
    let mut mem = match r.data_type {
        crate::raster::DataType::U8 => create!(u8, U8),
        crate::raster::DataType::I8 => create!(i8, I8),
        crate::raster::DataType::U16 => create!(u16, U16),
        crate::raster::DataType::I16 => create!(i16, I16),
        crate::raster::DataType::U32 => create!(u32, U32),
        crate::raster::DataType::I32 => create!(i32, I32),
        crate::raster::DataType::U64 => create!(u64, U64),
        crate::raster::DataType::I64 => create!(i64, I64),
        crate::raster::DataType::F32 => create!(f32, F32),
        crate::raster::DataType::F64 => create!(f64, F64),
    };
    finish_copy(&mut mem, r, nodata, affine, path, &target, creation_options)
}

/// Sets a MEM dataset's georeferencing (`affine`, else the raster's) and nodata value, then
/// copies it with `target`.
fn finish_copy(
    mem: &mut GdalDataset,
    r: &crate::raster::Raster,
    nodata: Option<f64>,
    affine: Option<[f64; 6]>,
    path: &str,
    target: &gdal::Driver,
    creation_options: &[(String, String)],
) -> Result<()> {
    let gt = affine.unwrap_or_else(|| crate::geo_transform(r));
    mem.set_geo_transform(&gt).map_err(gdal_err)?;
    let crs = crate::crs::SpatialRef::from_raster_crs(&r.crs);
    let srs = match crs.epsg {
        Some(code) => gdal::spatial_ref::SpatialRef::from_epsg(code).ok(),
        None => crs.to_file_wkt().and_then(|wkt| gdal::spatial_ref::SpatialRef::from_wkt(&wkt).ok()),
    };
    if let Some(srs) = srs {
        mem.set_spatial_ref(&srs).map_err(gdal_err)?;
    }
    if let Some(nodata) = nodata {
        for b in 1..=mem.raster_count() {
            let mut band = mem.rasterband(b).map_err(gdal_err)?;
            match r.data_type {
                crate::raster::DataType::U64 => band.set_no_data_value_u64(Some(nodata as u64)),
                crate::raster::DataType::I64 => band.set_no_data_value_i64(Some(nodata as i64)),
                _ => band.set_no_data_value(Some(nodata)),
            }
            .map_err(gdal_err)?;
        }
    }
    let mut options = gdal::cpl::CslStringList::new();
    for (k, v) in creation_options {
        options.set_name_value(k, v).map_err(gdal_err)?;
    }
    mem.create_copy(target, path, &options).map_err(gdal_err)?;
    Ok(())
}

/// The short name of the GDAL driver that writes files with this path's extension (`.dxf`: `DXF`,
/// `.gdb`: `OpenFileGDB`, `.ntf`: `NITF`), among the drivers that create vector datasets
/// (`vector`) or rasters. `None` when no driver claims the extension, or several do.
pub fn driver_for_path(path: &str, vector: bool) -> Option<String> {
    let ext = crate::formats::extension(path)?;
    let capability = if vector { "DCAP_VECTOR" } else { "DCAP_RASTER" };
    let mut found: Vec<String> = Vec::new();
    for d in DriverManager::all() {
        let yes = |key: &str| d.metadata_item(key, "").is_some_and(|v| v.eq_ignore_ascii_case("YES"));
        // Vector datasets are written with `GDALCreate` (see [`write_vector`]), rasters either way.
        let creates = yes("DCAP_CREATE") || (!vector && yes("DCAP_CREATECOPY"));
        if !yes(capability) || !creates {
            continue;
        }
        let extensions = d.metadata_item("DMD_EXTENSIONS", "").or_else(|| d.metadata_item("DMD_EXTENSION", ""));
        if extensions.is_some_and(|e| e.split_whitespace().any(|x| x.eq_ignore_ascii_case(&ext))) {
            found.push(d.short_name());
        }
    }
    // GDAL's own choice between drivers sharing an extension (`GDALGetOutputDriversForDatasetName`):
    // the first, unless it is ambiguous.
    match found.as_slice() {
        [one] => Some(one.clone()),
        [first, ..] if ext.eq_ignore_ascii_case("gdb") => Some(first.clone()),
        _ => None,
    }
}

/// Writes vector layers with the GDAL vector driver of this short name (`DXF`, `MapInfo File`,
/// `OpenFileGDB`, `GML`, `SQLite`, `ODS`...), as `ogr2ogr -f` does: one layer per terrio layer,
/// with its fields, geometry type and CRS. `dataset_options` and `layer_options` are GDAL's
/// dataset and layer creation options (`-dsco`, `-lco`). An existing output is replaced.
pub fn write_vector(
    layers: &[Layer],
    path: &str,
    driver: &str,
    dataset_options: &[(String, String)],
    layer_options: &[(String, String)],
) -> Result<()> {
    if layers.is_empty() {
        return Err(Error::InvalidArgument("no layers to write".into()));
    }
    let _quiet = Quiet::new();
    let target =
        DriverManager::get_driver_by_name(driver).map_err(|e| Error::Unsupported(format!("GDAL has no driver '{driver}': {e}")))?;
    let is_vector = target.metadata_item("DCAP_VECTOR", "").is_some_and(|v| v.eq_ignore_ascii_case("YES"));
    if !is_vector || target.metadata_item("DCAP_CREATE", "").is_none() {
        return Err(Error::Unsupported(format!("GDAL's {driver} driver cannot create vector datasets")));
    }
    let p = std::path::Path::new(path);
    if p.exists() {
        // As `ogr2ogr -overwrite`: the driver deletes what it wrote (all of a shapefile's files),
        // anything else is removed as a file, or as a directory only when empty: a directory
        // that is not a dataset of the driver is left alone.
        if target.delete(path).is_err() && p.exists() {
            if !p.is_dir() {
                std::fs::remove_file(p)?;
            } else if std::fs::read_dir(p)?.next().is_none() {
                std::fs::remove_dir(p)?;
            } else {
                return Err(Error::InvalidArgument(format!("'{path}' is a directory that is not a {driver} dataset: not replaced")));
            }
        }
    }
    let mut options = gdal::cpl::CslStringList::new();
    for (k, v) in dataset_options {
        options.set_name_value(k, v).map_err(gdal_err)?;
    }
    let shown = crate::vfs::shown_local_path(path);
    let c_path = std::ffi::CString::new(path).map_err(|_| Error::InvalidArgument(format!("invalid path '{shown}'")))?;
    // SAFETY: GDALCreate with no bands and an unknown band type creates a vector dataset; the
    // returned handle is owned by the `Dataset`, which closes it.
    let mut ds = unsafe {
        let h = gdal_sys::GDALCreate(target.c_driver(), c_path.as_ptr(), 0, 0, 0, gdal_sys::GDALDataType::GDT_Unknown, options.as_ptr());
        if h.is_null() {
            let detail = last_error().unwrap_or_default();
            return Err(Error::InvalidData(format!("GDAL cannot create '{shown}': {}", crate::vsi::redact_diagnostic_location(&detail))));
        }
        GdalDataset::from_c_dataset(h)
    };
    let lco: Vec<String> = layer_options.iter().map(|(k, v)| format!("{k}={v}")).collect();
    let lco: Vec<&str> = lco.iter().map(String::as_str).collect();
    for layer in layers {
        write_layer(&mut ds, layer, &lco)?;
    }
    // Errors when the dataset is flushed and closed (field values a format cannot hold were
    // reported as warnings already).
    reset_last_error();
    ds.flush_cache().map_err(gdal_err)?;
    drop(ds);
    if let Some(e) = last_failure() {
        return Err(Error::InvalidData(format!("GDAL: writing '{shown}': {}", crate::vsi::redact_diagnostic_location(&e))));
    }
    Ok(())
}

/// Resets GDAL's thread-local last error before a call checked via [`last_failure`].
fn reset_last_error() {
    // SAFETY: resets the calling thread's last error.
    unsafe { gdal_sys::CPLErrorReset() };
}

/// GDAL's last error, if it was a failure (`CE_Failure` or worse) rather than a warning.
fn last_failure() -> Option<String> {
    // SAFETY: plain reads of the calling thread's last error.
    let failed = unsafe { gdal_sys::CPLGetLastErrorType() } >= gdal_sys::CPLErr::CE_Failure;
    failed.then(last_error).flatten()
}

/// GDAL's spatial reference for a layer's CRS, in GIS axis order (x, y as terrio stores them).
fn layer_srs(layer: &Layer) -> Option<gdal::spatial_ref::SpatialRef> {
    let crs = layer.crs.as_ref()?;
    let mut srs = match (crs.epsg, crs.wkt.as_deref()) {
        (Some(code), _) => gdal::spatial_ref::SpatialRef::from_epsg(code).ok(),
        (None, Some(wkt)) => gdal::spatial_ref::SpatialRef::from_definition(wkt).ok(),
        _ => None,
    }?;
    srs.set_axis_mapping_strategy(gdal::spatial_ref::AxisMappingStrategy::TraditionalGisOrder);
    Some(srs)
}

/// The geometry type of a layer's features when they share one, a single type and its multi
/// version counting as the multi type (polygons and multipolygons of a GeoPackage layer of
/// unknown type): some drivers (File Geodatabase) cannot create layers of unknown type.
fn common_geometry_type(layer: &Layer) -> Option<GeometryType> {
    use GeometryType as G;
    let mut found: Option<G> = None;
    for g in layer.features.iter().filter_map(|f| f.geometry.as_ref()) {
        let t = g.geom_type();
        found = Some(match (found, t) {
            (None, t) => t,
            (Some(a), b) if a == b => a,
            (Some(G::Point | G::MultiPoint), G::Point | G::MultiPoint) => G::MultiPoint,
            (Some(G::LineString | G::MultiLineString), G::LineString | G::MultiLineString) => G::MultiLineString,
            (Some(G::Polygon | G::MultiPolygon), G::Polygon | G::MultiPolygon) => G::MultiPolygon,
            _ => return None,
        });
    }
    found
}

/// A single geometry as the multi geometry of a layer of that type (`-nlt PROMOTE_TO_MULTI`), so
/// that formats with strict types (SpatiaLite, File Geodatabase) take the polygons of a
/// multipolygon layer.
fn promote(g: &Geometry, layer_type: Option<GeometryType>) -> Option<Geometry> {
    Some(match (g, layer_type?) {
        (Geometry::Point(c), GeometryType::MultiPoint) => Geometry::MultiPoint(vec![c.clone()]),
        (Geometry::LineString(l), GeometryType::MultiLineString) => Geometry::MultiLineString(vec![l.clone()]),
        (Geometry::Polygon { exterior, interiors }, GeometryType::MultiPolygon) => {
            Geometry::MultiPolygon(vec![(exterior.clone(), interiors.clone())])
        }
        _ => return None,
    })
}

/// The OGR geometry type of a layer: its declared type (else the type its features share), with Z
/// and/or M when its geometries carry heights or measures (GDAL 3.13 `OGR_GT_SetZ` / `OGR_GT_SetM`).
fn ogr_geometry_type(layer: &Layer) -> OGRwkbGeometryType::Type {
    use OGRwkbGeometryType as W;
    let mut ty = match layer.geom_type.or_else(|| common_geometry_type(layer)) {
        Some(GeometryType::Point) => W::wkbPoint,
        Some(GeometryType::LineString) => W::wkbLineString,
        Some(GeometryType::Polygon) => W::wkbPolygon,
        Some(GeometryType::MultiPoint) => W::wkbMultiPoint,
        Some(GeometryType::MultiLineString) => W::wkbMultiLineString,
        Some(GeometryType::MultiPolygon) => W::wkbMultiPolygon,
        Some(GeometryType::GeometryCollection) => W::wkbGeometryCollection,
        Some(GeometryType::CircularString) => W::wkbCircularString,
        Some(GeometryType::CompoundCurve) => W::wkbCompoundCurve,
        Some(GeometryType::CurvePolygon) => W::wkbCurvePolygon,
        Some(GeometryType::MultiCurve) => W::wkbMultiCurve,
        Some(GeometryType::MultiSurface) => W::wkbMultiSurface,
        None => return W::wkbUnknown,
    };
    let (mut has_z, mut has_m) = (false, false);
    for g in layer.features.iter().filter_map(|f| f.geometry.as_ref()) {
        let (z, m) = crate::vector::geometry_dims(g);
        has_z |= z;
        has_m |= m;
        if has_z && has_m {
            break;
        }
    }
    // SAFETY: pure functions of their arguments.
    unsafe {
        if has_z {
            ty = gdal_sys::OGR_GT_SetZ(ty);
        }
        if has_m {
            ty = gdal_sys::OGR_GT_SetM(ty);
        }
    }
    ty
}

fn write_layer(ds: &mut GdalDataset, layer: &Layer, lco: &[&str]) -> Result<()> {
    let srs = layer_srs(layer);
    let gdal_layer = ds
        .create_layer(gdal::vector::LayerOptions {
            name: &layer.name,
            srs: srs.as_ref(),
            ty: ogr_geometry_type(layer),
            options: (!lco.is_empty()).then_some(lco),
        })
        .map_err(|e| {
            Error::InvalidData(format!("GDAL cannot create layer '{}' ({}): {e}", layer.name, last_error().unwrap_or_default()))
        })?;
    // Fields, and the index GDAL gave each (drivers may rename or drop fields, as DXF's fixed
    // schema does).
    let mut indices = Vec::with_capacity(layer.schema.fields().len());
    for field in layer.schema.fields() {
        let (t, subtype) = match field.field_type {
            FieldType::Integer => (OGRFieldType::OFTInteger64, gdal_sys::OGRFieldSubType::OFSTNone),
            FieldType::Float => (OGRFieldType::OFTReal, gdal_sys::OGRFieldSubType::OFSTNone),
            FieldType::Boolean => (OGRFieldType::OFTInteger, gdal_sys::OGRFieldSubType::OFSTBoolean),
            FieldType::Blob => (OGRFieldType::OFTBinary, gdal_sys::OGRFieldSubType::OFSTNone),
            FieldType::Date => (OGRFieldType::OFTDate, gdal_sys::OGRFieldSubType::OFSTNone),
            FieldType::DateTime => (OGRFieldType::OFTDateTime, gdal_sys::OGRFieldSubType::OFSTNone),
            FieldType::Json => (OGRFieldType::OFTString, gdal_sys::OGRFieldSubType::OFSTJSON),
            FieldType::Text => (OGRFieldType::OFTString, gdal_sys::OGRFieldSubType::OFSTNone),
        };
        let name =
            std::ffi::CString::new(field.name.as_str()).map_err(|_| Error::InvalidArgument(format!("field name '{}'", field.name)))?;
        // SAFETY: the field definition is created, configured, copied into the layer by
        // `OGR_L_CreateField` and destroyed here; the layer handle is valid while `gdal_layer`
        // lives. A driver that cannot create a field (DXF's fixed schema) leaves it out, as
        // `ogr2ogr` warns and goes on.
        unsafe {
            let defn = gdal_sys::OGR_Fld_Create(name.as_ptr(), t);
            if field.width > 0 {
                gdal_sys::OGR_Fld_SetWidth(defn, i32::try_from(field.width).unwrap_or(0));
            }
            if field.precision > 0 {
                gdal_sys::OGR_Fld_SetPrecision(defn, i32::try_from(field.precision).unwrap_or(0));
            }
            gdal_sys::OGR_Fld_SetSubType(defn, subtype);
            gdal_sys::OGR_L_CreateField(gdal_layer.c_layer(), defn, 1);
            gdal_sys::OGR_Fld_Destroy(defn);
        }
        indices.push(gdal_layer.defn().field_index(&field.name).ok());
    }
    let defn = gdal_layer.defn();
    let layer_type = layer.geom_type.or_else(|| common_geometry_type(layer));
    for (i, f) in layer.features.iter().enumerate() {
        let mut feature = gdal::vector::Feature::new(defn).map_err(gdal_err)?;
        if let Some(fid) = f.fid {
            // SAFETY: `feature` holds a valid OGRFeatureH; `OGR_F_SetFID` records the requested FID.
            unsafe { gdal_sys::OGR_F_SetFID(feature.c_feature(), fid) };
        }
        if let Some(g) = &f.geometry {
            let wkb = match promote(g, layer_type) {
                Some(multi) => crate::vector::to_wkb(&multi),
                None => crate::vector::to_wkb(g),
            };
            let geometry = gdal::vector::Geometry::from_wkb(&wkb).map_err(gdal_err)?;
            feature.set_geometry(geometry).map_err(gdal_err)?;
        }
        for (value, index) in f.attributes.iter().zip(&indices) {
            let Some(index) = *index else { continue };
            set_value(&mut feature, index, value)?;
        }
        feature.create(&gdal_layer).map_err(|e| {
            Error::InvalidData(format!("GDAL cannot write feature {i} of '{}' ({}): {e}", layer.name, last_error().unwrap_or_default()))
        })?;
    }
    Ok(())
}

fn set_value(feature: &mut gdal::vector::Feature, index: usize, value: &FieldValue) -> Result<()> {
    match value {
        FieldValue::Null => feature.set_field_null(index),
        FieldValue::Integer(v) => feature.set_field_integer64(index, *v),
        FieldValue::Float(v) => feature.set_field_double(index, *v),
        FieldValue::Boolean(v) => feature.set_field_integer(index, i32::from(*v)),
        // GDAL parses dates and times from their ISO 8601 text.
        FieldValue::Text(s) | FieldValue::Date(s) | FieldValue::DateTime(s) => feature.set_field_string(index, s),
        FieldValue::Blob(b) => {
            let (Ok(i), Ok(n)) = (i32::try_from(index), i32::try_from(b.len())) else { return Ok(()) };
            // SAFETY: the feature handle is valid; GDAL copies the `n` bytes.
            unsafe { gdal_sys::OGR_F_SetFieldBinary(feature.c_feature(), i, n, b.as_ptr().cast()) };
            Ok(())
        }
    }
    .map_err(gdal_err)
}

/// A unique `/vsimem/` directory for one call.
fn mem_dir() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!("/vsimem/terrio-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))
}

/// Removes a `/vsimem/` directory and everything in it.
fn remove_mem_dir(dir: &str) {
    if let Ok(c) = std::ffi::CString::new(dir) {
        // SAFETY: a NUL-terminated path; GDAL removes the in-memory files under it.
        unsafe { gdal_sys::VSIRmdirRecursive(c.as_ptr()) };
    }
}

/// The last component of a file name, or `data` when it has none.
fn mem_file_name(name: &str) -> String {
    match std::path::Path::new(name).file_name().and_then(|s| s.to_str()) {
        Some(n) if !n.is_empty() && n != "." && n != ".." => n.to_string(),
        _ => "data".to_string(),
    }
}

/// Runs `f` on the path of `bytes` as a GDAL in-memory file named `name` (`/vsimem/...`), then
/// frees it. Datasets are read whole, so nothing refers to the file afterwards.
fn with_mem_file<T>(bytes: Vec<u8>, name: &str, f: impl FnOnce(&str) -> Result<T>) -> Result<T> {
    let dir = mem_dir();
    let path = format!("{dir}/{}", mem_file_name(name));
    gdal::vsi::create_mem_file(&path, bytes).map_err(gdal_err)?;
    let result = f(&path);
    remove_mem_dir(&dir);
    result
}

/// Opens a dataset from its bytes with GDAL, through its in-memory file system (`/vsimem/`), as
/// [`open`] opens a path. `name` is a file name: some drivers need its extension. Zip archives
/// are read through `/vsizip/` (a zipped shapefile).
pub fn open_bytes(bytes: Vec<u8>, name: &str) -> Result<Dataset> {
    open_bytes_with(bytes, name, &VectorOpenOptions::default())
}

/// The list types of layers renamed to `stem`, each given with the names of its JSON fields: a
/// field keeps its list type only when every layer with a JSON field of that name declares it,
/// and [`VectorDataset::with_list_types`] keeps it only when they agree on it.
fn renamed_list_types(
    renamed: &[(std::collections::BTreeMap<String, OgrType>, std::collections::BTreeSet<String>)],
    stem: &str,
) -> crate::drivers::vector::geojson::ListTypes {
    renamed
        .iter()
        .map(|(lists, _)| {
            let shared =
                lists.iter().filter(|(field, _)| renamed.iter().all(|(other, json)| other.contains_key(*field) || !json.contains(*field)));
            (stem.to_string(), shared.map(|(f, t)| (f.clone(), *t)).collect::<Vec<_>>())
        })
        .filter(|(_, fields)| !fields.is_empty())
        .collect()
}

/// [`open_bytes`] with vector open options.
pub(crate) fn open_bytes_with(bytes: Vec<u8>, name: &str, options: &VectorOpenOptions) -> Result<Dataset> {
    let zipped = bytes.starts_with(b"PK\x03\x04");
    with_mem_file(bytes, name, |path| {
        let result = open_with(path, options);
        match result {
            Err(_) if zipped => open_with(&format!("/vsizip/{path}"), options),
            r => r,
        }
    })
    .map(|ds| match ds {
        // Name the layers after the file, not the in-memory path.
        Dataset::Vector(mut v) => {
            let stem = std::path::Path::new(name).file_stem().and_then(|s| s.to_str()).unwrap_or("layer").to_string();
            // The list types and JSON fields of each layer renamed.
            let mut renamed = Vec::new();
            for l in &mut v.layers {
                if l.name.starts_with("/vsimem/") || l.name.starts_with("terrio-") {
                    let lists = v.list_types.remove(&l.name).unwrap_or_default();
                    let json: std::collections::BTreeSet<String> =
                        l.schema.fields().iter().filter(|f| f.field_type == FieldType::Json).map(|f| f.name.clone()).collect();
                    renamed.push((lists, json));
                    l.name = stem.clone();
                }
            }
            let lists = renamed_list_types(&renamed, &stem);
            Dataset::Vector(v.with_list_types(lists))
        }
        r => r,
    })
}

/// Opens the vector layers of a dataset from its bytes with GDAL (see [`open_bytes`]).
pub fn open_vector_bytes(bytes: Vec<u8>, name: &str, options: &VectorOpenOptions) -> Result<VectorDataset> {
    match open_bytes_with(bytes, name, options)? {
        Dataset::Vector(v) => Ok(v),
        Dataset::Raster(_) => Err(Error::Unsupported(format!("'{name}' is a raster, not a vector dataset"))),
    }
}

/// The bytes of what GDAL wrote under a `/vsimem/` directory: the file `main` itself, or a zip
/// archive of every file written when there are several (a shapefile and its sidecars, a File
/// Geodatabase directory), with their paths relative to the directory.
fn collect_mem_dir(dir: &str, main: &str) -> Result<Vec<u8>> {
    use std::io::Write;
    let mut entries: Vec<String> = gdal::vsi::read_dir(dir, true)
        .map_err(gdal_err)?
        .into_iter()
        .filter_map(|p| p.to_str().map(|s| s.trim_end_matches('/').to_string()))
        .collect();
    entries.sort();
    let mut files = Vec::new();
    for rel in entries {
        let full = format!("{dir}/{rel}");
        // Directories have no buffer: they are skipped. So are GDAL's `.aux.xml` sidecars (PAM),
        // which hold what the format cannot.
        if rel.ends_with(".aux.xml") {
            continue;
        }
        if let Ok(bytes) = gdal::vsi::get_vsi_mem_file_bytes_owned(&full) {
            files.push((rel, full, bytes));
        }
    }
    if let [(_, full, _)] = files.as_slice()
        && full == main
    {
        return Ok(files.pop().map(|f| f.2).unwrap_or_default());
    }
    if files.is_empty() {
        return Err(Error::InvalidData(format!("GDAL wrote nothing for '{}'", main.rsplit('/').next().unwrap_or(main))));
    }
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for (rel, _, bytes) in files {
        zip.start_file(rel, opts)?;
        zip.write_all(&bytes)?;
    }
    Ok(zip.finish()?.into_inner())
}

/// Writes a raster to bytes with the GDAL driver of this short name, through GDAL's in-memory
/// file system (see [`write_raster`]). `name` is the file name the driver writes (its extension
/// matters to some); formats of several files come back as a zip archive of them. GDAL's
/// `.aux.xml` sidecar is left out: what only it holds (such as the nodata value of a format
/// without one) is not in the bytes.
pub fn write_raster_bytes(ds: &RasterDataset, name: &str, driver: &str, creation_options: &[(String, String)]) -> Result<Vec<u8>> {
    let dir = mem_dir();
    let path = format!("{dir}/{}", mem_file_name(name));
    let result = write_raster(ds, &path, driver, creation_options).and_then(|()| collect_mem_dir(&dir, &path));
    remove_mem_dir(&dir);
    result
}

/// Writes vector layers to bytes with the GDAL driver of this short name, through GDAL's
/// in-memory file system (see [`write_vector`]). Formats of several files (a shapefile, a File
/// Geodatabase directory) come back as a zip archive of them.
pub fn write_vector_bytes(
    layers: &[Layer],
    name: &str,
    driver: &str,
    dataset_options: &[(String, String)],
    layer_options: &[(String, String)],
) -> Result<Vec<u8>> {
    let dir = mem_dir();
    let path = format!("{dir}/{}", mem_file_name(name));
    let result = write_vector(layers, &path, driver, dataset_options, layer_options).and_then(|()| collect_mem_dir(&dir, &path));
    remove_mem_dir(&dir);
    result
}

/// Silences GDAL's error and warning messages (they are returned as errors instead) while alive.
struct Quiet;

impl Quiet {
    fn new() -> Self {
        // SAFETY: pushes a handler GDAL provides on the calling thread's handler stack; `drop`
        // pops it on the same thread.
        unsafe { gdal_sys::CPLPushErrorHandler(Some(gdal_sys::CPLQuietErrorHandler)) };
        Quiet
    }
}

impl Drop for Quiet {
    fn drop(&mut self) {
        // SAFETY: pops the handler `new` pushed.
        unsafe { gdal_sys::CPLPopErrorHandler() };
    }
}

fn gdal_err(e: gdal::errors::GdalError) -> Error {
    Error::InvalidData(format!("GDAL: {e}"))
}

/// The name GDAL opens a terrio location by: remote and archived files through GDAL's virtual
/// file systems, and anything else (GDAL dataset names included) as it is.
fn gdal_name(path: &str) -> String {
    fn name(loc: &Location) -> Option<String> {
        Some(match loc {
            Location::Local(p) => p.to_str()?.to_string(),
            Location::Url(u) => format!("/vsicurl/{u}"),
            Location::S3 { bucket, key } => format!("/vsis3/{bucket}/{key}"),
            Location::Zip { archive, inner } => {
                format!("/vsizip/{}{}", name(archive)?, inner.as_deref().map(|i| format!("/{i}")).unwrap_or_default())
            }
            Location::Subfile { source, offset, length } => match length {
                Some(len) => format!("/vsisubfile/{offset}_{len},{}", name(source)?),
                None => format!("/vsisubfile/{offset},{}", name(source)?),
            },
        })
    }
    // GDAL's own virtual file names and dataset names (`HDF5:"f.h5"://x`) go through untouched.
    if path.starts_with("/vsi") || path.contains(":\"") {
        return path.to_string();
    }
    name(&Location::parse(path)).unwrap_or_else(|| path.to_string())
}

/// GDAL's opaque nested reads cannot enforce the native origin-only redirect policy.
pub(crate) fn check_redirect_policy() -> Result<()> {
    if crate::config::get("TERRIO_HTTP_FOLLOW_CROSS_ORIGIN").is_some_and(|v| !v.trim().is_empty() && !crate::config::is_yes(v.trim())) {
        return Err(Error::InvalidArgument(
            "TERRIO_HTTP_FOLLOW_CROSS_ORIGIN: GDAL reads cannot enforce origin-only redirects; use a native reader or enable cross-origin redirects".into(),
        ));
    }
    Ok(())
}

fn vector_open_options(options: &VectorOpenOptions) -> Result<Vec<String>> {
    let mut out = Vec::new();
    if let Some(enc) = options.shapefile.encoding.as_deref() {
        let canonical = crate::drivers::vector::shapefile::canonical_encoding_name(enc)?;
        out.push(format!("ENCODING={canonical}"));
    }
    Ok(out)
}

fn gdal_open(path: &str, flags: GdalOpenFlags) -> Result<GdalDataset> {
    gdal_open_with(path, flags, &[])
}

fn gdal_open_with(path: &str, flags: GdalOpenFlags, open_options: &[&str]) -> Result<GdalDataset> {
    check_redirect_policy()?;
    crate::stac::check_gdal_asset_read()?;
    // Every dataset GDAL opens (a `GDAL:` name, the fallback for what terrio's drivers cannot read,
    // bytes through `/vsimem/`) is opened by the GDAL backend, whose own drivers pick the format:
    // only if the process-wide allow-list of each kind asked for has the GDAL driver.
    use crate::formats::Kind;
    for (flag, kind) in [(GdalOpenFlags::GDAL_OF_RASTER, Kind::Raster), (GdalOpenFlags::GDAL_OF_VECTOR, Kind::Vector)] {
        if flags.contains(flag) {
            crate::formats::check_driver_allowed(RasterDriver::Gdal.name(), path, kind)?;
        }
    }
    let name = gdal_name(path);
    let options =
        DatasetOptions { open_flags: flags, open_options: (!open_options.is_empty()).then_some(open_options), ..Default::default() };
    GdalDataset::open_ex(&name, options).map_err(|e| match e {
        gdal::errors::GdalError::NullPointer { .. } => Error::Unsupported(format!(
            "'{path}': GDAL cannot open it ({})",
            last_error().unwrap_or_else(|| "format not recognized".into())
        )),
        e => gdal_err(e),
    })
}

/// GDAL's last error message, if any.
fn last_error() -> Option<String> {
    // SAFETY: CPLGetLastErrorMsg returns a pointer to a thread-local, NUL-terminated string.
    let msg = unsafe { std::ffi::CStr::from_ptr(gdal_sys::CPLGetLastErrorMsg()) }.to_string_lossy().into_owned();
    (!msg.is_empty()).then_some(msg)
}

fn subdatasets_of(ds: &GdalDataset) -> Vec<(String, String)> {
    let items = ds.metadata_domain("SUBDATASETS").unwrap_or_default();
    let get = |key: String| {
        items.iter().find_map(|kv| kv.split_once('=').filter(|(k, _)| k.eq_ignore_ascii_case(&key)).map(|(_, v)| v.to_string()))
    };
    (1..).map_while(|i| get(format!("SUBDATASET_{i}_NAME")).map(|n| (n, get(format!("SUBDATASET_{i}_DESC")).unwrap_or_default()))).collect()
}

fn raster_from(ds: &GdalDataset, path: &str) -> Result<RasterDataset> {
    if ds.raster_count() == 0 {
        let subdatasets = subdatasets_of(ds);
        let Some((first, _)) = subdatasets.first() else {
            return Err(Error::Unsupported(format!("'{path}' has no raster bands")));
        };
        let sub = gdal_open(first, GdalOpenFlags::GDAL_OF_RASTER)?;
        let mut out = raster_from(&sub, first)?;
        out.raster.metadata.retain(|(k, _)| !k.starts_with("SUBDATASET_"));
        for (i, (name, desc)) in subdatasets.iter().enumerate() {
            out.raster.metadata.push((format!("SUBDATASET_{}_NAME", i + 1), name.clone()));
            out.raster.metadata.push((format!("SUBDATASET_{}_DESC", i + 1), desc.clone()));
        }
        return Ok(out);
    }
    let (cols, rows) = ds.raster_size();
    let bands = ds.raster_count();
    let first = ds.rasterband(1).map_err(gdal_err)?;
    // SAFETY: plain queries of a valid band handle and a data type.
    let raw_type = unsafe { gdal_sys::GDALGetRasterDataType(first.c_rasterband()) };
    // What the dataset declares, before its bands are read: a complex band is two parts of half
    // its size (`GDALGetDataTypeSizeBytes` counts both).
    // SAFETY: plain queries of a data type.
    let (complex, size) = unsafe { (gdal_sys::GDALDataTypeIsComplex(raw_type) != 0, gdal_sys::GDALGetDataTypeSizeBytes(raw_type)) };
    let size = usize::try_from(size).unwrap_or(0);
    let parts = if complex { 2 } else { 1 };
    let sample_bytes = if complex { complex_read_type(raw_type).1.size_bytes() } else { size };
    crate::declared::check_bytes(cols, rows, bands * parts, sample_bytes, complex)?;
    if complex {
        return complex_raster_from(ds, &first, raw_type, path);
    }
    let band_type = first.band_type();
    macro_rules! read {
        ($t:ty, $v:ident) => {{
            let mut all: Vec<$t> = Vec::with_capacity(cols * rows * bands);
            for b in 1..=bands {
                let band = ds.rasterband(b).map_err(gdal_err)?;
                let buffer = band.read_band_as::<$t>().map_err(gdal_err)?;
                all.extend_from_slice(buffer.data());
            }
            RasterData::$v(all)
        }};
    }
    let data = match band_type {
        GdalDataType::UInt8 => read!(u8, U8),
        GdalDataType::Int8 => read!(i8, I8),
        GdalDataType::UInt16 => read!(u16, U16),
        GdalDataType::Int16 => read!(i16, I16),
        GdalDataType::UInt32 => read!(u32, U32),
        GdalDataType::Int32 => read!(i32, I32),
        GdalDataType::UInt64 => read!(u64, U64),
        GdalDataType::Int64 => read!(i64, I64),
        GdalDataType::Float32 => read!(f32, F32),
        GdalDataType::Float64 => read!(f64, F64),
        // Complex and unknown types (CInt16, CFloat32...) have no equivalent in terrio's model.
        _ => return Err(Error::Unsupported(format!("'{path}': GDAL band type {} is not supported", band_type.name()))),
    };
    let nodata = match band_type {
        GdalDataType::UInt64 => first.no_data_value_u64().map(|v| v as f64),
        GdalDataType::Int64 => first.no_data_value_i64().map(|v| v as f64),
        _ => first.no_data_value(),
    };
    let raster =
        common::make_raster(cols, rows, bands, data, ds.geo_transform().unwrap_or(common::NO_GEOTRANSFORM), dataset_crs(ds), nodata)?;
    finish_raster(ds, &first, raster, nodata.is_some(), false)
}

/// The CRS of a GDAL dataset.
fn dataset_crs(ds: &GdalDataset) -> crate::raster::CrsInfo {
    ds.spatial_ref().ok().and_then(|srs| srs_to_crs(&srs)).unwrap_or_default()
}

/// A dataset of complex bands (`CInt16`... `CFloat64`), read as pairs of real and imaginary bands.
fn complex_raster_from(
    ds: &GdalDataset,
    first: &gdal::raster::RasterBand,
    t: gdal_sys::GDALDataType::Type,
    path: &str,
) -> Result<RasterDataset> {
    let (cols, rows) = ds.raster_size();
    let bands = ds.raster_count();
    let data = read_complex(ds, t, cols, rows, bands).map_err(|e| Error::InvalidData(format!("'{path}': {e}")))?;
    let nodata = first.no_data_value();
    let raster =
        common::make_raster(cols, rows, bands * 2, data, ds.geo_transform().unwrap_or(common::NO_GEOTRANSFORM), dataset_crs(ds), nodata)?;
    finish_raster(ds, first, raster, nodata.is_some(), true)
}

/// Adds a GDAL dataset's scale, offset, metadata, subdatasets and geolocation arrays to a raster
/// read from it.
fn finish_raster(
    ds: &GdalDataset,
    first: &gdal::raster::RasterBand,
    mut raster: crate::raster::Raster,
    has_nodata: bool,
    complex: bool,
) -> Result<RasterDataset> {
    if let Some(scale) = first.scale().filter(|s| *s != 1.0) {
        raster.metadata.push(("scale_factor".into(), format!("{scale}")));
    }
    if let Some(offset) = first.offset().filter(|o| *o != 0.0) {
        raster.metadata.push(("add_offset".into(), format!("{offset}")));
    }
    for item in ds.metadata_domain("").unwrap_or_default() {
        if let Some((k, v)) = item.split_once('=') {
            raster.metadata.push((k.to_string(), v.to_string()));
        }
    }
    for (i, (name, desc)) in subdatasets_of(ds).into_iter().enumerate() {
        raster.metadata.push((format!("SUBDATASET_{}_NAME", i + 1), name));
        raster.metadata.push((format!("SUBDATASET_{}_DESC", i + 1), desc));
    }
    let mut out = RasterDataset::with_driver(raster, RasterDriver::Gdal, has_nodata);
    out.complex = complex;
    out.geotransform_present = Some(ds.geo_transform().is_ok());
    let geolocation: Vec<(String, String)> = ds
        .metadata_domain("GEOLOCATION")
        .unwrap_or_default()
        .iter()
        .filter_map(|item| item.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())))
        .collect();
    out.geolocation = crate::Geolocation::from_items(&geolocation);
    Ok(out)
}

/// terrio's CRS for a GDAL spatial reference: the EPSG code GDAL identifies (as `gdalsrsinfo -e`
/// does), with GDAL's WKT; terrio's own identification when GDAL finds no code.
fn srs_to_crs(srs: &gdal::spatial_ref::SpatialRef) -> Option<crate::raster::CrsInfo> {
    let wkt = srs.to_wkt().ok().filter(|w| !w.is_empty())?;
    let code = match (srs.auth_name().as_deref(), srs.auth_code()) {
        (Some("EPSG"), Ok(code)) => u32::try_from(code).ok(),
        _ => epsg_match(srs).or_else(|| {
            // GDAL's identification of UTM zones and common geographic CRSs (NITF's UTM zones).
            let mut srs = srs.clone();
            srs.auto_identify_epsg().ok()?;
            (srs.auth_name().as_deref() == Some("EPSG")).then(|| srs.auth_code().ok().and_then(|c| u32::try_from(c).ok())).flatten()
        }),
    };
    Some(match code {
        Some(code) => {
            let stored = crate::raster::CrsInfo { epsg: Some(code), wkt: Some(wkt), proj4: None };
            crate::raster::CrsInfo { wkt: crate::crs::raster_crs_wkt(&stored), ..stored }
        }
        None => common::crs_from_text(&wkt).unwrap_or_else(|| crate::raster::CrsInfo { wkt: Some(wkt), ..Default::default() }),
    })
}

/// The EPSG CRS GDAL matches a spatial reference with, with at least 90 % confidence.
fn epsg_match(srs: &gdal::spatial_ref::SpatialRef) -> Option<u32> {
    // SAFETY: OSRFindMatches returns an array of `n` owned spatial references and their
    // confidences; both are read, then freed with the functions GDAL documents for them.
    unsafe {
        let mut n = 0;
        let mut confidences: *mut std::ffi::c_int = std::ptr::null_mut();
        let matches = gdal_sys::OSRFindMatches(srs.to_c_hsrs(), std::ptr::null_mut(), &mut n, &mut confidences);
        if matches.is_null() {
            return None;
        }
        let mut found = None;
        for i in 0..usize::try_from(n).unwrap_or(0) {
            if *confidences.add(i) < 90 {
                continue;
            }
            let m = *matches.add(i);
            let name = gdal_sys::OSRGetAuthorityName(m, std::ptr::null());
            let code = gdal_sys::OSRGetAuthorityCode(m, std::ptr::null());
            if !name.is_null() && !code.is_null() && std::ffi::CStr::from_ptr(name).to_bytes() == b"EPSG" {
                found = std::ffi::CStr::from_ptr(code).to_str().ok().and_then(|c| c.parse().ok());
                break;
            }
        }
        gdal_sys::OSRFreeSRSArray(matches);
        gdal_sys::VSIFree(confidences.cast());
        found
    }
}

fn vector_from(ds: GdalDataset, path: &str, options: &VectorOpenOptions) -> Result<VectorDataset> {
    let mut budget = VectorBudget::from_env()?;
    let names: Vec<String> = ds.layers().map(|l| l.name()).collect();
    if names.is_empty() {
        return Err(Error::Unsupported(format!("'{path}' has no vector layers")));
    }
    let available: Vec<&str> = names.iter().map(String::as_str).collect();
    let selected = crate::dataset::layer_selection(&options.layers, &available, Some(strip_prefix(path).unwrap_or(path)), false)?;
    let (mut layers, mut lists) = (Vec::new(), Vec::new());
    for (mut layer, keep) in ds.layers().zip(selected) {
        let name = layer.name();
        if !keep {
            continue;
        }
        if let Some((x0, y0, x1, y1)) = options.spatial_filter {
            layer.set_spatial_filter_rect(x0, y0, x1, y1);
        }
        let (mut output, list_fields) = layer_from(&mut layer, &name, &mut budget)?;
        options.keep_range(&mut output);
        layers.push(output);
        lists.push(list_fields);
    }
    // `finish_vector` names unnamed layers after the file: use the path without GDAL's syntax.
    let ds = finish_vector(layers, strip_prefix(path).unwrap_or(path), VectorDriver::Gdal);
    let lists = ds.layers.iter().zip(lists).filter(|(_, l)| !l.is_empty()).map(|(layer, l)| (layer.name.clone(), l)).collect();
    Ok(ds.with_list_types(lists))
}

/// Bounds the estimated retained vector data across every selected layer of one read.
/// GDAL's own parser allocations and temporary conversions are outside this budget.
struct VectorBudget {
    remaining: usize,
    limit: usize,
}

impl VectorBudget {
    fn from_env() -> Result<Self> {
        let limit = match std::env::var("TERRIO_GDAL_MAX_VECTOR_BYTES") {
            Ok(value) => value.trim().parse::<usize>().ok().filter(|n| *n > 0),
            Err(std::env::VarError::NotPresent) => Some(1 << 30),
            Err(_) => None,
        }
        .ok_or_else(|| Error::InvalidArgument("TERRIO_GDAL_MAX_VECTOR_BYTES must be a positive integer".into()))?;
        Ok(Self { remaining: limit, limit })
    }

    fn charge(&mut self, bytes: usize) -> Result<()> {
        self.remaining = self
            .remaining
            .checked_sub(bytes)
            .ok_or_else(|| Error::ResourceLimit(format!("GDAL vector data exceeds TERRIO_GDAL_MAX_VECTOR_BYTES={}", self.limit)))?;
        Ok(())
    }
}

/// The OGR type of a GDAL field of a list type, with its subtype (`IntegerList` of booleans,
/// `RealList` of single-precision reals), or `None` for a field of another type.
fn list_type(kind: OGRFieldType::Type, subtype: gdal_sys::OGRFieldSubType::Type) -> Option<OgrType> {
    use gdal_sys::OGRFieldSubType as S;
    let field_type = match kind {
        OGRFieldType::OFTIntegerList => OgrFieldType::IntegerList,
        OGRFieldType::OFTInteger64List => OgrFieldType::Integer64List,
        OGRFieldType::OFTRealList => OgrFieldType::RealList,
        OGRFieldType::OFTStringList => OgrFieldType::StringList,
        _ => return None,
    };
    let subtype = match subtype {
        S::OFSTBoolean => OgrFieldSubType::Boolean,
        S::OFSTInt16 => OgrFieldSubType::Int16,
        S::OFSTFloat32 => OgrFieldSubType::Float32,
        _ => OgrFieldSubType::None,
    };
    Some(OgrType { field_type, subtype })
}

/// A layer GDAL reads, with the OGR types of its list fields (see
/// [`VectorDataset::list_types`]): their values are JSON arrays of that type, booleans for an
/// `IntegerList` of the `Boolean` subtype. A `String` field of the `JSON` subtype is JSON text.
fn layer_from(layer: &mut gdal::vector::Layer, name: &str, budget: &mut VectorBudget) -> Result<(Layer, Vec<(String, OgrType)>)> {
    budget.charge(name.len())?;
    let mut out = Layer::new(name);
    let defn = layer.defn();
    out.geom_type = geometry_type(defn.geometry_type());
    let field_count = defn.fields().count();
    budget.charge(std::mem::size_of::<Layer>())?;
    budget.charge(field_count.saturating_mul(std::mem::size_of::<FieldDef>() + std::mem::size_of::<OGRFieldType::Type>()))?;
    // Check cheap counts before reading even the first feature of a huge sparse layer.
    if layer.has_capability(LayerCaps::OLCFastFeatureCount)
        && let Some(count) = layer.try_feature_count()
    {
        let per_feature = std::mem::size_of::<Feature>().saturating_add(field_count.saturating_mul(std::mem::size_of::<FieldValue>()));
        let bytes = usize::try_from(count).ok().and_then(|n| n.checked_mul(per_feature));
        if bytes.is_none_or(|n| n > budget.remaining) {
            return Err(Error::ResourceLimit(format!("GDAL vector data exceeds TERRIO_GDAL_MAX_VECTOR_BYTES={}", budget.limit)));
        }
    }
    let kinds: Vec<OGRFieldType::Type> = defn.fields().map(|f| f.field_type()).collect();
    // SAFETY: a read-only query of the field definitions of the layer's live definition, by the
    // indices of its fields.
    let subtypes: Vec<gdal_sys::OGRFieldSubType::Type> =
        (0..kinds.len()).map(|i| unsafe { gdal_sys::OGR_Fld_GetSubType(gdal_sys::OGR_FD_GetFieldDefn(defn.c_defn(), i as i32)) }).collect();
    let mut lists = Vec::new();
    let mut boolean_lists = vec![false; kinds.len()];
    for (k, field) in defn.fields().enumerate() {
        let t = match field.field_type() {
            OGRFieldType::OFTInteger | OGRFieldType::OFTInteger64 => FieldType::Integer,
            OGRFieldType::OFTReal => FieldType::Float,
            OGRFieldType::OFTDate => FieldType::Date,
            OGRFieldType::OFTDateTime => FieldType::DateTime,
            OGRFieldType::OFTBinary => FieldType::Blob,
            OGRFieldType::OFTIntegerList | OGRFieldType::OFTInteger64List | OGRFieldType::OFTRealList | OGRFieldType::OFTStringList => {
                FieldType::Json
            }
            OGRFieldType::OFTString if subtypes[k] == gdal_sys::OGRFieldSubType::OFSTJSON => FieldType::Json,
            _ => FieldType::Text,
        };
        let field_name = field.name();
        budget.charge(field_name.len())?;
        if let Some(list) = list_type(kinds[k], subtypes[k]) {
            boolean_lists[k] = list.subtype == OgrFieldSubType::Boolean;
            lists.push((field_name.clone(), list));
        }
        let mut def = FieldDef::new(field_name, t);
        if field.width() > 0 {
            def = def.width(field.width() as usize);
        }
        if field.precision() > 0 {
            def = def.precision(field.precision() as usize);
        }
        out.add_field(def);
    }
    if let Some(srs) = layer.spatial_ref()
        && let Some(crs) = srs_to_crs(&srs)
    {
        match crs.epsg {
            Some(code) => out.set_crs_epsg(Some(code)),
            None => {
                if let Some(wkt) = &crs.wkt {
                    budget.charge(wkt.len())?;
                }
                out.set_crs_wkt(crs.wkt);
            }
        }
    }
    let mut features = layer.features();
    let mut i = 0usize;
    loop {
        // `OGR_L_GetNextFeature` returns NULL both at end of layer and on a fatal read error
        // (verified with GDAL 3.12.2 and 3.13.3); reset before each fetch so a failure surfaced at
        // iteration end is reported rather than returning a truncated layer.
        reset_last_error();
        let Some(feature) = features.next() else {
            if let Some(e) = last_failure() {
                return Err(Error::InvalidData(format!(
                    "GDAL: reading layer '{}': {}",
                    out.name,
                    crate::vsi::redact_diagnostic_location(&e)
                )));
            }
            break;
        };
        // Null/missing values still occupy a full FieldValue each. Charge before allocation.
        budget.charge(std::mem::size_of::<Feature>())?;
        budget.charge(kinds.len().saturating_mul(std::mem::size_of::<FieldValue>()))?;
        let geometry = feature.geometry().map(|g| geometry_from(g, budget)).transpose()?.flatten();
        let mut attributes = Vec::new();
        attributes.try_reserve_exact(kinds.len()).map_err(|_| Error::ResourceLimit("GDAL: cannot allocate feature attributes".into()))?;
        for (k, kind) in kinds.iter().enumerate() {
            let value = if *kind == OGRFieldType::OFTDateTime {
                datetime_field(&feature, k)
            } else if let Some(list) = list_field(&feature, k, *kind, boolean_lists[k]) {
                list
            } else {
                match feature.field(k) {
                    Ok(Some(v)) => value_from(v),
                    Ok(None) if *kind == OGRFieldType::OFTBinary => binary_field(&feature, k),
                    _ => FieldValue::Null,
                }
            };
            let bytes = match &value {
                FieldValue::Text(s) | FieldValue::Date(s) | FieldValue::DateTime(s) => s.len(),
                FieldValue::Blob(b) => b.len(),
                _ => 0,
            };
            budget.charge(bytes)?;
            attributes.push(value);
        }
        out.features.try_reserve(1).map_err(|_| Error::ResourceLimit("GDAL: cannot allocate features".into()))?;
        out.push(Feature { fid: feature.fid().unwrap_or(i as u64), geometry, attributes });
        i += 1;
    }
    Ok((out, lists))
}

fn geometry_type(t: OGRwkbGeometryType::Type) -> Option<GeometryType> {
    Some(match gdal::vector::geometry_type_flatten(t) {
        OGRwkbGeometryType::wkbPoint => GeometryType::Point,
        OGRwkbGeometryType::wkbLineString => GeometryType::LineString,
        OGRwkbGeometryType::wkbPolygon => GeometryType::Polygon,
        OGRwkbGeometryType::wkbMultiPoint => GeometryType::MultiPoint,
        OGRwkbGeometryType::wkbMultiLineString => GeometryType::MultiLineString,
        OGRwkbGeometryType::wkbMultiPolygon => GeometryType::MultiPolygon,
        OGRwkbGeometryType::wkbGeometryCollection => GeometryType::GeometryCollection,
        OGRwkbGeometryType::wkbCircularString => GeometryType::CircularString,
        OGRwkbGeometryType::wkbCompoundCurve => GeometryType::CompoundCurve,
        OGRwkbGeometryType::wkbCurvePolygon => GeometryType::CurvePolygon,
        OGRwkbGeometryType::wkbMultiCurve => GeometryType::MultiCurve,
        OGRwkbGeometryType::wkbMultiSurface => GeometryType::MultiSurface,
        _ => return None,
    })
}

// Coord stores XY and optional Z/M (48 bytes on our 64-bit targets, versus 16 bytes per XY
// WKB vertex). Allowing for vector spare capacity and nested containers, eight is a deliberately
// conservative storage estimate, not exact heap accounting or a process-memory bound.
const WKB_STORAGE_FACTOR: usize = 8;

/// A GDAL geometry as a terrio one, through WKB; curves are linearized as GDAL does by default.
fn geometry_from(g: &gdal::vector::Geometry, budget: &mut VectorBudget) -> Result<Option<Geometry>> {
    if g.is_empty() {
        return Ok(None);
    }
    // SAFETY: a read-only size query on the valid borrowed geometry of this feature.
    // gdal's safe API exposes WKB export, which allocates before returning its size.
    let original_size = unsafe { gdal_sys::OGR_G_WkbSizeEx(g.c_geometry()) };
    budget.charge(original_size.saturating_mul(WKB_STORAGE_FACTOR))?;
    if original_size == 0 {
        return Err(Error::InvalidData("GDAL: cannot size the geometry WKB".into()));
    }
    let mut original = crate::dataset::fallible::filled_now(original_size, 0u8, "GDAL geometry WKB")
        .map_err(|error| Error::ResourceLimit(error.to_string()))?;
    // SAFETY: a valid borrowed geometry; the buffer holds the size GDAL reported above.
    let exported = unsafe { gdal_sys::OGR_G_ExportToWkb(g.c_geometry(), gdal_sys::OGRwkbByteOrder::wkbNDR, original.as_mut_ptr()) };
    if exported == gdal_sys::OGRErr::OGRERR_NOT_ENOUGH_MEMORY {
        return Err(Error::ResourceLimit("GDAL: cannot export geometry WKB".into()));
    }
    if exported == gdal_sys::OGRErr::OGRERR_NONE
        && let Ok(geometry) = Geometry::from_wkb(&original)
    {
        return Ok(Some(geometry));
    }
    drop(original);
    // SAFETY: `g` is a valid geometry; the linear copy GDAL returns is owned here and destroyed
    // after its WKB is exported.
    let wkb = unsafe {
        let linear = gdal_sys::OGR_G_GetLinearGeometry(g.c_geometry(), 0.0, std::ptr::null_mut());
        if linear.is_null() {
            return Err(Error::InvalidData(format!("GDAL: cannot linearize a {}", g.geometry_name())));
        }
        let size = gdal_sys::OGR_G_WkbSizeEx(linear);
        if size == 0 {
            gdal_sys::OGR_G_DestroyGeometry(linear);
            return Err(Error::InvalidData("GDAL: cannot size linearized geometry WKB".into()));
        }
        // Curves may expand by orders of magnitude. Charge the retained linear result,
        // not just the compact source, before exporting or decoding its WKB.
        if let Err(error) = budget.charge(size.saturating_sub(original_size).saturating_mul(WKB_STORAGE_FACTOR)) {
            gdal_sys::OGR_G_DestroyGeometry(linear);
            return Err(error);
        }
        let mut wkb = match crate::dataset::fallible::filled_now(size, 0u8, "GDAL linearized geometry WKB") {
            Ok(bytes) => bytes,
            Err(error) => {
                gdal_sys::OGR_G_DestroyGeometry(linear);
                return Err(Error::ResourceLimit(error.to_string()));
            }
        };
        let rv = gdal_sys::OGR_G_ExportToWkb(linear, gdal_sys::OGRwkbByteOrder::wkbNDR, wkb.as_mut_ptr());
        gdal_sys::OGR_G_DestroyGeometry(linear);
        if rv == gdal_sys::OGRErr::OGRERR_NOT_ENOUGH_MEMORY {
            return Err(Error::ResourceLimit("GDAL: cannot export linearized geometry WKB".into()));
        }
        if rv != gdal_sys::OGRErr::OGRERR_NONE {
            return Err(Error::InvalidData(format!("GDAL: cannot export a {} as WKB", g.geometry_name())));
        }
        wkb
    };
    Ok(Some(Geometry::from_wkb(&wkb)?))
}

fn value_from(v: GdalValue) -> FieldValue {
    let json = |items: Vec<serde_json::Value>| FieldValue::Text(serde_json::Value::Array(items).to_string());
    match v {
        GdalValue::IntegerValue(i) => FieldValue::Integer(i.into()),
        GdalValue::Integer64Value(i) => FieldValue::Integer(i),
        GdalValue::RealValue(x) => FieldValue::Float(x),
        GdalValue::StringValue(s) => FieldValue::Text(s),
        GdalValue::DateValue(d) => FieldValue::Date(d.to_string()),
        // layer_from intercepts every OFTDateTime before this converted-value match:
        // only the original feature retains the timezone flag datetime_field needs.
        GdalValue::DateTimeValue(t) => FieldValue::DateTime(t.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true)),
        GdalValue::IntegerListValue(v) => json(v.into_iter().map(Into::into).collect()),
        GdalValue::Integer64ListValue(v) => json(v.into_iter().map(Into::into).collect()),
        GdalValue::RealListValue(v) => json(v.into_iter().map(Into::into).collect()),
        GdalValue::StringListValue(v) => json(v.into_iter().map(Into::into).collect()),
    }
}

/// The value of a list field as a JSON array of its type, booleans for a boolean list (reals that
/// are not finite as null, which JSON has no other way to hold), null when the field is null or
/// unset, or `None` for a field of another type. Read here rather than with the gdal crate's
/// `Feature::field`, which makes a slice of the null pointer GDAL gives for an empty numeric list
/// and gives an unset string list as an empty one.
fn list_field(feature: &gdal::vector::Feature, field: usize, kind: OGRFieldType::Type, boolean: bool) -> Option<FieldValue> {
    use serde_json::Value;
    list_type(kind, gdal_sys::OGRFieldSubType::OFSTNone)?;
    let index = i32::try_from(field).ok()?;
    // The `len` values GDAL points to, none for a null pointer; expanded inside the unsafe block
    // below, where the pointer is one GDAL returned with that length.
    macro_rules! values {
        ($ptr:expr, $len:expr) => {{
            let ptr = $ptr;
            match usize::try_from($len) {
                Ok(n) if n > 0 && !ptr.is_null() => std::slice::from_raw_parts(ptr, n),
                _ => &[],
            }
        }};
    }
    // SAFETY: the feature owns its live handle, and the index comes from its definition. The
    // lists GDAL returns stay owned by the feature and are copied before it changes.
    let items: Vec<Value> = unsafe {
        let f = feature.c_feature();
        if gdal_sys::OGR_F_IsFieldSetAndNotNull(f, index) == 0 {
            return Some(FieldValue::Null);
        }
        let mut len = 0;
        match kind {
            OGRFieldType::OFTIntegerList => {
                let v = values!(gdal_sys::OGR_F_GetFieldAsIntegerList(f, index, &mut len), len);
                if boolean { v.iter().map(|&i| Value::from(i != 0)).collect() } else { v.iter().map(|&i| Value::from(i)).collect() }
            }
            OGRFieldType::OFTInteger64List => {
                values!(gdal_sys::OGR_F_GetFieldAsInteger64List(f, index, &mut len), len).iter().map(|&i| Value::from(i)).collect()
            }
            OGRFieldType::OFTStringList => {
                let mut items = Vec::new();
                let mut p = gdal_sys::OGR_F_GetFieldAsStringList(f, index);
                while !p.is_null() && !(*p).is_null() {
                    items.push(Value::from(std::ffi::CStr::from_ptr(*p).to_string_lossy().into_owned()));
                    p = p.add(1);
                }
                items
            }
            _ => values!(gdal_sys::OGR_F_GetFieldAsDoubleList(f, index, &mut len), len).iter().map(|&x| Value::from(x)).collect(),
        }
    };
    Some(FieldValue::Text(Value::Array(items).to_string()))
}

/// Retain milliseconds and the raw timezone flag using GDAL's DateTimeEx API.
/// Reference validation: GDAL 3.13.3; this API also exists in earlier GDAL releases.
/// The gdal crate's DateTime conversion truncates seconds and conflates unknown zones with UTC.
fn datetime_field(feature: &gdal::vector::Feature, field: usize) -> FieldValue {
    let Ok(index) = i32::try_from(field) else { return FieldValue::Null };
    let (mut year, mut month, mut day, mut hour, mut minute, mut zone) = (0, 0, 0, 0, 0, 0);
    let mut second = 0.0;
    // SAFETY: feature owns the live handle, index comes from its field definition,
    // and all output pointers refer to initialized values for the duration of the call.
    let success = unsafe {
        let handle = feature.c_feature();
        if gdal_sys::OGR_F_IsFieldSetAndNotNull(handle, index) == 0 {
            return FieldValue::Null;
        }
        gdal_sys::OGR_F_GetFieldAsDateTimeEx(handle, index, &mut year, &mut month, &mut day, &mut hour, &mut minute, &mut second, &mut zone)
    };
    if success == 0 || !(0.0..61.0).contains(&second) {
        return FieldValue::Null;
    }
    let Some(date) = chrono::NaiveDate::from_ymd_opt(year, month as u32, day as u32) else { return FieldValue::Null };
    let Some(time) = date.and_hms_opt(hour as u32, minute as u32, 0) else { return FieldValue::Null };
    // GDAL exposes float seconds with millisecond accuracy. Round away float noise;
    // adding to the minute also handles a fractional value rounding into the next minute.
    let milliseconds = (f64::from(second) * 1000.0).round() as i64;
    let Some(time) = time.checked_add_signed(chrono::TimeDelta::milliseconds(milliseconds)) else { return FieldValue::Null };
    let pattern = if milliseconds % 1000 == 0 { "%Y-%m-%dT%H:%M:%S" } else { "%Y-%m-%dT%H:%M:%S%.3f" };
    let mut text = time.format(pattern).to_string();
    match zone {
        0 | 1 => (), // unknown or local time: neither asserts UTC
        100 => text.push('Z'),
        _ => {
            let minutes = (zone - 100) * 15;
            if chrono::FixedOffset::east_opt(minutes * 60).is_none() {
                return FieldValue::Null;
            }
            text.push_str(&format!("{}{:02}:{:02}", if minutes < 0 { '-' } else { '+' }, minutes.abs() / 60, minutes.abs() % 60));
        }
    }
    FieldValue::DateTime(text)
}

fn binary_field(feature: &gdal::vector::Feature, field: usize) -> FieldValue {
    let Ok(index) = i32::try_from(field) else { return FieldValue::Null };
    // SAFETY: the feature handle is valid while `feature` lives; GDAL returns a pointer to its own
    // buffer of `len` bytes, copied before the feature can change.
    unsafe {
        let handle = feature.c_feature();
        if gdal_sys::OGR_F_IsFieldSetAndNotNull(handle, index) == 0 {
            return FieldValue::Null;
        }
        let mut len = 0;
        let ptr = gdal_sys::OGR_F_GetFieldAsBinary(handle, index, &mut len);
        if ptr.is_null() || len <= 0 {
            return FieldValue::Blob(Vec::new());
        }
        FieldValue::Blob(std::slice::from_raw_parts(ptr, len as usize).to_vec())
    }
}

#[cfg(test)]
mod limits_tests {
    #[test]
    fn renamed_layers_keep_a_list_type_only_when_every_json_field_declares_it() {
        use crate::ops::vector_schema::{OgrFieldType, OgrType};
        let t = |f: OgrFieldType| OgrType { field_type: f, subtype: Default::default() };
        let set = |n: &[&str]| n.iter().map(|s| s.to_string()).collect::<std::collections::BTreeSet<_>>();
        let a: std::collections::BTreeMap<String, OgrType> =
            [("x".to_string(), t(OgrFieldType::IntegerList)), ("y".to_string(), t(OgrFieldType::RealList))].into();
        // `x` is a JSON field of the second layer that it does not declare; `y` it does not have.
        let renamed = vec![(a, set(&["x", "y"])), (Default::default(), set(&["x"]))];
        assert_eq!(super::renamed_list_types(&renamed, "s"), vec![("s".to_string(), vec![("y".to_string(), t(OgrFieldType::RealList))])]);
    }

    use super::*;

    /// A real GDAL read, checked against GDAL 3.13.3. Sparse fields still require dense cells.
    #[test]
    fn sparse_vector_reads_obey_the_budget() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sparse.json");
        let fields: Vec<_> = (0..100).map(|i| format!(r#"{{"name":"f{i}","type":"esriFieldTypeString"}}"#)).collect();
        std::fs::write(
            &path,
            format!(r#"{{"fields":[{}],"features":[{}]}}"#, fields.join(","), vec![r#"{"attributes":{}}"#; 100].join(",")),
        )
        .unwrap();
        let ds = gdal_open(path.to_str().unwrap(), GdalOpenFlags::GDAL_OF_VECTOR).unwrap();
        let mut layer = ds.layer(0).unwrap();
        let mut budget = VectorBudget { remaining: 32_000, limit: 32_000 };
        assert!(matches!(layer_from(&mut layer, "sparse", &mut budget), Err(Error::ResourceLimit(_))));
        let mut budget = VectorBudget { remaining: 1 << 20, limit: 1 << 20 };
        let out = layer_from(&mut layer, "sparse", &mut budget).unwrap().0;
        assert_eq!(out.features.len(), 100);
        // GDAL 3.13.3 exposes absent ESRIJSON string attributes as empty strings.
        assert_eq!(out.features[0].attributes, vec![FieldValue::Text(String::new()); 100]);
    }

    /// Curved geometries from GDAL 3.13.3 are preserved as native terrio curve types and obey
    /// the retained geometry budget.
    #[test]
    fn curved_geometries_are_preserved_and_obey_budget() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("curves.gpkg");
        let driver = gdal::DriverManager::get_driver_by_name("GPKG").unwrap();
        let mut ds = driver.create_vector_only(&path).unwrap();
        let mut layer = ds
            .create_layer(gdal::vector::LayerOptions { name: "curves", ty: OGRwkbGeometryType::wkbCircularString, ..Default::default() })
            .unwrap();
        layer.create_feature(gdal::vector::Geometry::from_wkt("CIRCULARSTRING (1 0,-1 0,1 0)").unwrap()).unwrap();
        let mut budget = VectorBudget { remaining: 100, limit: 100 };
        assert!(matches!(layer_from(&mut layer, "curves", &mut budget), Err(Error::ResourceLimit(_))));
        let mut budget = VectorBudget { remaining: 20000, limit: 20000 };
        let out = layer_from(&mut layer, "curves", &mut budget).unwrap().0;
        assert_eq!(out.geom_type, Some(GeometryType::CircularString));
        assert!(matches!(out.features[0].geometry, Some(Geometry::CircularString(ref cs)) if cs.len() == 3));
    }

    /// Retained metadata is included in the estimate, with GDAL 3.13.3.
    #[test]
    fn vector_names_and_custom_crs_obey_the_budget() {
        let dir = tempfile::tempdir().unwrap();
        let driver = gdal::DriverManager::get_driver_by_name("GPKG").unwrap();
        let mut ds = driver.create_vector_only(dir.path().join("metadata.gpkg")).unwrap();
        {
            let mut layer = ds.create_layer(Default::default()).unwrap();
            let mut budget = VectorBudget { remaining: 1000, limit: 1000 };
            assert!(matches!(layer_from(&mut layer, &"n".repeat(2048), &mut budget), Err(Error::ResourceLimit(_))));
        }
        let wkt = format!("LOCAL_CS[\"{}\",UNIT[\"metre\",1]]", "custom".repeat(1024));
        let srs = gdal::spatial_ref::SpatialRef::from_wkt(&wkt).unwrap();
        let mut layer = ds.create_layer(gdal::vector::LayerOptions { name: "custom", srs: Some(&srs), ..Default::default() }).unwrap();
        let mut budget = VectorBudget { remaining: 1000, limit: 1000 };
        assert!(matches!(layer_from(&mut layer, "custom", &mut budget), Err(Error::ResourceLimit(_))));
        let mut budget = VectorBudget { remaining: 20_000, limit: 20_000 };
        assert!(layer_from(&mut layer, "custom", &mut budget).is_ok());
        assert!(budget.remaining < 14_000);
    }

    /// GDAL 3.13.3's count must respect a GeoPackage filter before the budget preflight.
    #[test]
    fn filtered_geopackage_counts_only_retained_features() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("points.gpkg");
        {
            let driver = gdal::DriverManager::get_driver_by_name("GPKG").unwrap();
            let mut ds = driver.create_vector_only(&path).unwrap();
            let mut layer = ds
                .create_layer(gdal::vector::LayerOptions { name: "points", ty: OGRwkbGeometryType::wkbPoint, ..Default::default() })
                .unwrap();
            for x in 0..100 {
                layer.create_feature(gdal::vector::Geometry::from_wkt(&format!("POINT ({x} 0)")).unwrap()).unwrap();
            }
        }
        let ds = gdal_open(path.to_str().unwrap(), GdalOpenFlags::GDAL_OF_VECTOR).unwrap();
        let mut layer = ds.layer(0).unwrap();
        layer.set_spatial_filter_rect(1.5, -1.0, 2.5, 1.0);
        let mut budget = VectorBudget { remaining: 1000, limit: 1000 };
        assert_eq!(layer_from(&mut layer, "points", &mut budget).unwrap().0.len(), 1);
        layer.clear_spatial_filter();
        let mut budget = VectorBudget { remaining: 1000, limit: 1000 };
        assert!(matches!(layer_from(&mut layer, "points", &mut budget), Err(Error::ResourceLimit(_))));
    }

    #[test]
    fn vector_payload_and_multiple_layers_share_the_budget() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("text.geojson");
        std::fs::write(&path, format!(r#"{{"type":"FeatureCollection","features":[{{"type":"Feature","properties":{{"text":"{}"}},"geometry":{{"type":"Point","coordinates":[1,2]}}}}]}}"#, "x".repeat(8192))).unwrap();
        let ds = gdal_open(path.to_str().unwrap(), GdalOpenFlags::GDAL_OF_VECTOR).unwrap();
        let mut layer = ds.layer(0).unwrap();
        let mut budget = VectorBudget { remaining: 4096, limit: 4096 };
        assert!(matches!(layer_from(&mut layer, "text", &mut budget), Err(Error::ResourceLimit(_))));
        let mut budget = VectorBudget { remaining: 16_384, limit: 16_384 };
        assert!(layer_from(&mut layer, "first", &mut budget).is_ok());
        assert!(matches!(layer_from(&mut layer, "second", &mut budget), Err(Error::ResourceLimit(_))));
    }
}

#[cfg(test)]
mod crs_tests {
    /// GDAL 3.13.3 preserves explicit WKT even when its root identifies a known EPSG code.
    #[test]
    fn supplied_definition_is_kept_with_identified_code() {
        let registry = crate::crs::SpatialRef::from_epsg(4979).unwrap().to_wkt().unwrap();
        let custom = registry.replacen("WGS 84", "Custom WGS 84", 1);
        let srs = gdal::spatial_ref::SpatialRef::from_wkt(&custom).unwrap();
        let expected = srs.to_wkt().unwrap();
        assert!(expected.contains("Custom WGS 84"));
        let actual = super::srs_to_crs(&srs).unwrap();
        assert_eq!(actual.epsg, Some(4979));
        assert_eq!(actual.wkt, Some(expected));
    }
}

#[cfg(test)]
mod tests {
    /// GDAL 3.13.3 keeps local/unknown flags distinct from explicit UTC in memory.
    #[test]
    fn datetime_field_keeps_gdal_timezone_flags() {
        use gdal::vector::{LayerAccess, LayerOptions, OGRFieldType};
        let mut dataset = gdal::DriverManager::get_driver_by_name("Memory").unwrap().create_vector_only("").unwrap();
        let layer = dataset.create_layer(LayerOptions::default()).unwrap();
        layer.create_defn_fields(&[("time", OGRFieldType::OFTDateTime)]).unwrap();
        let mut feature = gdal::vector::Feature::new(layer.defn()).unwrap();
        assert_eq!(super::datetime_field(&feature, 0), crate::FieldValue::Null);
        for (zone, suffix) in [(0, ""), (1, ""), (100, "Z"), (114, "+03:30"), (86, "-03:30")] {
            // SAFETY: feature is live and owns a DateTime field at index zero.
            unsafe { gdal_sys::OGR_F_SetFieldDateTimeEx(feature.c_feature(), 0, 2024, 3, 15, 10, 30, 5.25, zone) };
            assert_eq!(super::datetime_field(&feature, 0), crate::FieldValue::DateTime(format!("2024-03-15T10:30:05.250{suffix}")));
        }
        feature.set_field_null(0).unwrap();
        assert_eq!(super::datetime_field(&feature, 0), crate::FieldValue::Null);
    }

    #[test]
    fn memory_file_cleanup_removes_only_the_calls_directory() {
        // Keep another directory alive so a failed or empty root listing cannot pass vacuously.
        super::with_mem_file(vec![9], "sentinel.bin", |sentinel| {
            for fail in [false, true] {
                let mut directory = String::new();
                let result = super::with_mem_file(vec![1, 2, 3], "input.bin", |path| {
                    directory = path.rsplit_once('/').unwrap().0.to_string();
                    gdal::vsi::create_mem_file(format!("{path}.aux.xml"), vec![4, 5]).unwrap();
                    if fail { Err(crate::Error::InvalidArgument("test refusal".into())) } else { Ok(()) }
                });
                assert_eq!(result.is_err(), fail);
                let name = directory.rsplit_once('/').unwrap().1;
                assert!(gdal::vsi::read_dir("/vsimem/", false).unwrap().iter().all(|p| p.to_string_lossy() != name));
                let parent = sentinel.rsplit_once('/').unwrap().0;
                assert!(gdal::vsi::read_dir(parent, false).unwrap().iter().any(|p| p.to_string_lossy() == "sentinel.bin"));
            }
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn open_vector_forwards_shapefile_encoding_override() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("enc.shp");
        let path_str = path.to_str().unwrap();
        let mut layer = crate::Layer::new("enc");
        layer.add_field(crate::FieldDef::new("name", crate::FieldType::Text));
        layer.push(crate::Feature {
            fid: 0,
            geometry: Some(crate::Geometry::point(1.0, 2.0)),
            attributes: vec![crate::FieldValue::Text("abcd".into())],
        });
        crate::drivers::vector::shapefile::write(&layer, path_str).unwrap();

        // Replace the .dbf with CP1252 bytes (`€uro`) and a conflicting UTF-8 .cpg.
        let text = b"\x80uro";
        let mut dbf = vec![0u8; 65];
        dbf[0] = 3;
        dbf[4..8].copy_from_slice(&1u32.to_le_bytes());
        dbf[8..10].copy_from_slice(&65u16.to_le_bytes());
        dbf[10..12].copy_from_slice(&(1 + text.len() as u16).to_le_bytes());
        dbf[29] = 0x57;
        dbf[32..36].copy_from_slice(b"name");
        dbf[43] = b'C';
        dbf[48] = text.len() as u8;
        dbf[64] = 0x0D;
        dbf.push(b' ');
        dbf.extend_from_slice(text);
        dbf.push(0x1A);
        std::fs::write(dir.path().join("enc.dbf"), &dbf).unwrap();
        std::fs::write(dir.path().join("enc.cpg"), "UTF-8").unwrap();

        for enc in ["CP1252", "1252", "win1252"] {
            let mut opts = crate::VectorOpenOptions::default();
            assert!(opts.set("ENCODING", enc).unwrap());
            let ds = crate::open_vector(&format!("GDAL:{path_str}"), &opts).unwrap();
            assert_eq!(ds.layers[0].features[0].attributes[0], crate::FieldValue::Text("€uro".into()), "encoding={enc}");
        }
    }

    #[test]
    fn write_vector_preserves_m_coordinates() {
        use gdal::vector::LayerAccess;

        let dir = tempfile::tempdir().unwrap();

        let check_gpkg_zm = |path_str: &str, expected_z: i32, expected_m: i32| {
            let ds = gdal::Dataset::open_ex(
                path_str,
                gdal::DatasetOptions { open_flags: gdal::GdalOpenFlags::GDAL_OF_VECTOR, ..Default::default() },
            )
            .unwrap();
            let mut result = ds
                .execute_sql(
                    "SELECT z, m FROM gpkg_geometry_columns WHERE table_name = 'tracks'",
                    None,
                    gdal::vector::sql::Dialect::DEFAULT,
                )
                .unwrap()
                .unwrap();
            let row = result.features().next().expect("gpkg_geometry_columns row");
            let z = row.field_as_integer(0).unwrap().unwrap();
            let m = row.field_as_integer(1).unwrap().unwrap();
            assert_eq!((z, m), (expected_z, expected_m), "{path_str}: gpkg_geometry_columns (z, m)");
        };

        // Case 1: ZM LineString declares z=1, m=1 in GeoPackage metadata and preserves both ordinates.
        let zm_path = dir.path().join("zm.gpkg");
        let zm_str = zm_path.to_str().unwrap();
        let mut zm_layer = crate::Layer::new("tracks");
        zm_layer.geom_type = Some(crate::vector::GeometryType::LineString);
        zm_layer.push(crate::Feature {
            fid: 1,
            geometry: Some(crate::vector::Geometry::LineString(vec![
                crate::vector::Coord { x: 1.0, y: 2.0, z: Some(10.0), m: Some(100.5) },
                crate::vector::Coord { x: 3.0, y: 4.0, z: Some(20.0), m: Some(200.25) },
            ])),
            attributes: Vec::new(),
        });
        super::write_vector(&[zm_layer], zm_str, "GPKG", &[], &[]).unwrap();
        check_gpkg_zm(zm_str, 1, 1);
        let back_zm = super::open_vector(zm_str, &crate::VectorOpenOptions::default()).unwrap();
        match back_zm.layers[0].features[0].geometry.as_ref() {
            Some(crate::vector::Geometry::LineString(coords)) => {
                assert_eq!(coords.len(), 2);
                assert_eq!((coords[0].z, coords[0].m), (Some(10.0), Some(100.5)));
                assert_eq!((coords[1].z, coords[1].m), (Some(20.0), Some(200.25)));
            }
            other => panic!("expected LineString ZM, got {other:?}"),
        }

        // Case 2: M-only LineString (no Z) declares z=0, m=1 and preserves M without synthesizing Z.
        let m_path = dir.path().join("m_only.gpkg");
        let m_str = m_path.to_str().unwrap();
        let mut m_layer = crate::Layer::new("tracks");
        m_layer.geom_type = Some(crate::vector::GeometryType::LineString);
        m_layer.push(crate::Feature {
            fid: 1,
            geometry: Some(crate::vector::Geometry::LineString(vec![
                crate::vector::Coord { x: 1.0, y: 2.0, z: None, m: Some(42.5) },
                crate::vector::Coord { x: 3.0, y: 4.0, z: None, m: Some(84.75) },
            ])),
            attributes: Vec::new(),
        });
        super::write_vector(&[m_layer], m_str, "GPKG", &[], &[]).unwrap();
        check_gpkg_zm(m_str, 0, 1);
        let back_m = super::open_vector(m_str, &crate::VectorOpenOptions::default()).unwrap();
        match back_m.layers[0].features[0].geometry.as_ref() {
            Some(crate::vector::Geometry::LineString(coords)) => {
                assert_eq!(coords.len(), 2);
                assert_eq!((coords[0].z, coords[0].m), (None, Some(42.5)));
                assert_eq!((coords[1].z, coords[1].m), (None, Some(84.75)));
            }
            other => panic!("expected LineString M, got {other:?}"),
        }
    }

    #[cfg(feature = "flatgeobuf")]
    #[test]
    fn open_vector_reports_truncated_flatgeobuf_read_failure() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("good.fgb");
        let damaged = dir.path().join("damaged.fgb");
        let mut layer = crate::Layer::new("zones");
        layer.add_field(crate::FieldDef::new("name", crate::FieldType::Text));
        for k in 0..300usize {
            let x = k as f64 / 10.0;
            layer.push(crate::Feature {
                fid: k as u64,
                geometry: Some(crate::Geometry::polygon(
                    vec![
                        crate::vector::Coord::xy(x, 0.0),
                        crate::vector::Coord::xy(x + 0.1, 0.0),
                        crate::vector::Coord::xy(x + 0.1, 1.0),
                        crate::vector::Coord::xy(x, 1.0),
                        crate::vector::Coord::xy(x, 0.0),
                    ],
                    Vec::new(),
                )),
                attributes: vec![crate::FieldValue::Text(format!("zone {k}"))],
            });
        }
        crate::write_vector(&[layer], good.to_str().unwrap(), &crate::VectorWriteOptions::default()).unwrap();
        let bytes = std::fs::read(&good).unwrap();
        std::fs::write(&damaged, &bytes[..bytes.len() * 6 / 10]).unwrap();

        let intact = super::open_vector(good.to_str().unwrap(), &crate::VectorOpenOptions::default())
            .expect("intact FlatGeobuf should open cleanly through GDAL");
        assert_eq!(intact.layers.len(), 1);
        assert_eq!(intact.layers[0].features.len(), 300);

        let err = super::open_vector(damaged.to_str().unwrap(), &crate::VectorOpenOptions::default())
            .expect_err("truncated FlatGeobuf must fail instead of returning a partial layer");
        assert!(matches!(err, crate::Error::InvalidData(_)), "unexpected error: {err:?}");
        assert!(err.to_string().contains("zones"), "error should name the layer: {err}");
    }
}
