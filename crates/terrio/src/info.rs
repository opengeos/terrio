// Written to match the behavior of:
//   GDAL v3.13.3:
//     apps/gdalinfo_lib.cpp, apps/ogrinfo_lib.cpp
// No code is translated from these sources.

//! Dataset summaries, like `gdalinfo` and `ogrinfo`: [`info`] for an open dataset, [`info_path`]
//! for a path (reading GeoTIFFs and point clouds by their headers). Summaries print as text
//! ([`Info::to_text`]) and serialize to JSON.

use crate::LazyRaster;
use crate::crs::{SpatialRef, Transformer};
use crate::dataset::{Dataset, RasterDataset, VectorDataset};
use serde::Serialize;
use std::fmt::Write as _;

#[cfg(remote)]
pub use crate::drivers::vector::wfs::{ServiceInfo, ServiceLayerInfo};
pub use crate::histogram::Histogram;

/// The prefix of metadata items for terrio's own use (a netCDF band's packing, for
/// `terrio.rio`), which `info` does not show.
pub(crate) const INTERNAL: &str = "TERRIO#";

/// A summary of a dataset.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Info {
    /// A raster summary.
    Raster(Box<RasterInfo>),
    /// A vector summary.
    Vector(VectorInfo),
    /// Vector service metadata without materializing its feature layers.
    #[cfg(remote)]
    #[serde(rename = "vector")]
    VectorService(ServiceInfo),
    /// A point cloud summary.
    #[cfg(feature = "pointcloud")]
    #[cfg_attr(docsrs, doc(cfg(feature = "pointcloud")))]
    #[serde(rename = "pointcloud")]
    PointCloud(Box<crate::pointcloud::info::PointCloudInfo>),
}

/// A raster summary.
#[derive(Debug, Clone, Serialize)]
pub struct RasterInfo {
    /// The driver's short name.
    pub driver: String,
    /// Width and height in pixels.
    pub size: [usize; 2],
    /// The number of bands.
    pub band_count: usize,
    /// The geotransform.
    pub geo_transform: [f64; 6],
    /// The CRS.
    pub crs: CrsSummary,
    /// The bounds `[min_x, min_y, max_x, max_y]` in the raster's CRS.
    pub extent: [f64; 4],
    /// The bounds in WGS 84 longitude/latitude, when the CRS is known.
    pub wgs84_extent: Option<[f64; 4]>,
    /// The bands.
    pub bands: Vec<BandInfo>,
    /// The overview sizes `[width, height]`, largest first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub overviews: Vec<[usize; 2]>,
    /// Metadata key/value pairs.
    pub metadata: Vec<(String, String)>,
    /// The rasters the file holds besides this one, as GDAL's subdatasets.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub subdatasets: Vec<Subdataset>,
    /// GDAL's `GEOLOCATION` metadata: where the longitude and latitude arrays of a swath are.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub geolocation: Vec<(String, String)>,
}

/// A dataset inside a file (GDAL's subdatasets): a raster table of a GeoPackage, a netCDF
/// variable, an HDF5 dataset.
#[derive(Debug, Clone, Serialize)]
pub struct Subdataset {
    /// The name that opens it, such as `GPKG:file.gpkg:table`.
    pub name: String,
    /// A description.
    pub description: String,
}

/// A band's color table summary, matching `gdalinfo -json`'s `colorTable`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ColorTableInfo {
    /// Palette interpretation (`"RGB"`).
    pub palette: String,
    /// Number of entries in `entries`.
    pub count: usize,
    /// `[red, green, blue, alpha]` entries from index 0.
    pub entries: Vec<[u8; 4]>,
}

/// One band's summary.
#[derive(Debug, Clone, Serialize)]
pub struct BandInfo {
    /// The 1-based band number.
    pub band: usize,
    /// The data type, named as GDAL names it (`Byte`, `Int16`, `Float32`).
    pub data_type: String,
    /// The nodata value, if any. NaN and infinities serialize as `"nan"`, `"inf"` and `"-inf"`.
    #[serde(serialize_with = "serialize_nodata")]
    pub nodata: Option<f64>,
    /// Statistics, when requested.
    pub statistics: Option<Statistics>,
    /// The histogram, when requested: `gdalinfo -hist`'s (see [`InfoOptions::histogram`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub histogram: Option<Histogram>,
    /// The band's description, for drivers that give one (GRIB: its level).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The band's metadata items (GDAL's default domain), for drivers that give them (GRIB).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub metadata: Vec<(String, String)>,
    /// The offset added to scaled pixel values, as `gdalinfo -json` gives it: with the scale,
    /// when the band's scale is not 1 or its offset not 0 (an unset one is 0).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset: Option<f64>,
    /// The scale applied to pixel values, given with [`BandInfo::offset`] (an unset one is 1).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scale: Option<f64>,
    /// The unit of the band's values, as `gdalinfo -json`'s `unit`: when not empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// The band's color table, matching `gdalinfo -json`'s `colorTable`.
    #[serde(rename = "colorTable", skip_serializing_if = "Option::is_none")]
    pub color_table: Option<ColorTableInfo>,
    /// Category names of a classified band, matching `gdalinfo -json`'s `categories`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub categories: Vec<String>,
    /// The band's raster attribute table, matching `gdalinfo -json`'s `rat`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rat: Option<crate::RasterAttributeTable>,
}

/// A band's `(offset, scale)` as `gdalinfo` reports them (GDAL 3.13.2): both, when the scale is
/// not 1 or the offset not 0, with 0 and 1 for an unset one.
fn offset_scale(md: Option<&crate::BandMetadata>) -> (Option<f64>, Option<f64>) {
    let offset = md.and_then(|m| m.offset).unwrap_or(0.0);
    let scale = md.and_then(|m| m.scale).unwrap_or(1.0);
    if offset != 0.0 || scale != 1.0 { (Some(offset), Some(scale)) } else { (None, None) }
}

fn color_table_info(table: &[[u8; 4]], nodata: Option<f64>, driver: crate::formats::RasterDriver) -> Option<ColorTableInfo> {
    if table.is_empty() {
        return None;
    }
    let mut entries = table.to_vec();
    if matches!(driver, crate::formats::RasterDriver::GTiff | crate::formats::RasterDriver::Cog)
        && entries.iter().all(|c| c[3] == 255)
        && let Some(nd) = nodata
        && nd.is_finite()
        && nd >= 0.0
        && nd.fract() == 0.0
        && let Some(entry) = entries.get_mut(nd as usize)
    {
        entry[3] = 0;
    }
    Some(ColorTableInfo { palette: "RGB".into(), count: entries.len(), entries })
}

fn serialize_nodata<S: serde::Serializer>(v: &Option<f64>, s: S) -> Result<S::Ok, S::Error> {
    match v {
        None => s.serialize_none(),
        Some(x) if x.is_nan() => s.serialize_str("nan"),
        Some(x) if x.is_infinite() => s.serialize_str(if *x > 0.0 { "inf" } else { "-inf" }),
        Some(x) => s.serialize_f64(*x),
    }
}

/// Band statistics over the valid (not nodata) pixels.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Statistics {
    /// Minimum.
    pub min: f64,
    /// Maximum.
    pub max: f64,
    /// Mean.
    pub mean: f64,
    /// Population standard deviation.
    pub std_dev: f64,
    /// The number of valid pixels.
    pub valid_count: u64,
}

/// A CRS summary.
#[derive(Debug, Clone, Serialize)]
pub struct CrsSummary {
    /// The EPSG code.
    pub epsg: Option<u32>,
    /// The name.
    pub name: Option<String>,
    /// The WKT definition.
    pub wkt: Option<String>,
    /// The code of PROJ's ESRI authority, for a CRS with one rather than an EPSG code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub esri: Option<u32>,
}

impl CrsSummary {
    /// The CRS as reported. Its WKT is `to_wkt`, a NUL in a name (from a PROJJSON name) kept, and
    /// escaped in JSON output, as PROJ 9.8.1's `to_json` keeps it; unlike files, a report isn't
    /// read as a C string.
    pub(crate) fn new(s: &SpatialRef) -> Self {
        Self { epsg: s.epsg, name: s.name(), wkt: s.to_wkt(), esri: s.esri }
    }

    /// The authority code: `EPSG:4326` or `ESRI:54009`.
    pub fn code(&self) -> Option<String> {
        match (self.epsg, self.esri) {
            (Some(code), _) => Some(format!("EPSG:{code}")),
            (None, Some(code)) => Some(format!("ESRI:{code}")),
            (None, None) => None,
        }
    }

    /// The CRS as `info` prints it: `EPSG:4326 (WGS 84)`, else its name (an empty name or PROJ's
    /// placeholder "unknown" aside), else `unknown` when no definition is stored, else `custom CRS`.
    /// The CRS on one line of the text report. A NUL in its name (from a PROJJSON name) is
    /// written `\u0000`, as the JSON report escapes it, rather than sent to the terminal.
    pub(crate) fn line(&self) -> String {
        let name = self
            .name
            .as_deref()
            .filter(|n| !n.is_empty() && !n.eq_ignore_ascii_case("unknown"))
            .map(|n| crate::crs::escape_nul(n).into_owned());
        match (self.code(), name) {
            (Some(code), Some(name)) => format!("{code} ({name})"),
            (Some(code), None) => code,
            (None, Some(name)) => name,
            (None, None) if self.wkt.is_none() => "unknown".into(),
            (None, None) => "custom CRS".into(),
        }
    }
}

/// A vector summary.
#[derive(Debug, Clone, Serialize)]
pub struct VectorInfo {
    /// The driver's short name.
    pub driver: String,
    /// The layers.
    pub layers: Vec<LayerInfo>,
    /// The rasters the file also holds, as GDAL's subdatasets.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub subdatasets: Vec<Subdataset>,
}

/// One layer's summary.
#[derive(Debug, Clone, Serialize)]
pub struct LayerInfo {
    /// The layer name.
    pub name: String,
    /// The geometry type, or `Unknown` when the layer mixes types.
    pub geometry_type: String,
    /// The number of features.
    pub feature_count: usize,
    /// The CRS.
    pub crs: CrsSummary,
    /// The bounds `[min_x, min_y, max_x, max_y]`, when there are geometries.
    pub extent: Option<[f64; 4]>,
    /// The attribute fields.
    pub fields: Vec<FieldInfo>,
}

/// An attribute field's summary.
#[derive(Debug, Clone, Serialize)]
pub struct FieldInfo {
    /// The field name.
    pub name: String,
    /// The field type.
    pub field_type: String,
}

/// Options for [`info`].
#[derive(Debug, Clone, Copy, Default)]
pub struct InfoOptions {
    /// Compute band statistics (reads every pixel).
    pub statistics: bool,
    /// Compute band histograms as `gdalinfo -hist` does (reads every pixel): 256 buckets over
    /// the type's range for Byte and Int8 bands, otherwise over GDAL's approximate minimum and
    /// maximum (or the exact ones when statistics are computed too) widened by half a bucket; a
    /// histogram stored in the `.aux.xml` sidecar is used as it is.
    pub histogram: bool,
}

/// Summarizes a dataset.
pub fn info(ds: &Dataset, options: &InfoOptions) -> Info {
    match ds {
        Dataset::Raster(r) => Info::Raster(Box::new(raster_info(r, options))),
        Dataset::Vector(v) => Info::Vector(vector_info(v)),
    }
}

/// Summarizes a raster dataset.
pub fn raster_info(ds: &RasterDataset, options: &InfoOptions) -> RasterInfo {
    raster_info_at(ds, options, None, None)
}

/// Summarizes a raster dataset read from `path` (whose sidecar files hold stored statistics and
/// histograms), with its lazily opened GeoTIFF (its blocks and overviews) when there is one.
fn raster_info_at(ds: &RasterDataset, options: &InfoOptions, path: Option<&str>, mut lazy: Option<&mut LazyRaster>) -> RasterInfo {
    let r = &ds.raster;
    let crs = ds.crs();
    let gt = ds.geo_transform();
    let extent = if crate::dataset::is_north_up(&gt) {
        [r.x_min, r.y_min, r.x_max(), r.y_max()]
    } else {
        corner_extent(&corners(&gt, r.cols, r.rows))
    };
    // A complex band's statistics and histogram are those of its real parts, as GDAL's.
    let part = if ds.complex { 2 } else { 1 };
    let bands = (0..ds.band_count())
        .map(|b| {
            let statistics = options.statistics.then(|| band_statistics(ds, b * part)).flatten();
            let histogram = options
                .histogram
                .then(|| {
                    let ctx = histogram_context(ds, b * part, path, lazy.as_deref_mut());
                    crate::histogram::default_histogram(ds, b * part, &ctx, statistics.map(|s| (s.min, s.max)))
                })
                .flatten();
            let md = ds.band_metadata.get(b);
            let (offset, scale) = offset_scale(md);
            let nodata = ds.band_nodata(b * part + 1);
            BandInfo {
                band: b + 1,
                data_type: ds.data_type_name(),
                nodata,
                statistics,
                histogram,
                description: md.and_then(|m| m.description.clone()),
                metadata: md.map(|m| m.items.clone()).unwrap_or_default(),
                offset,
                scale,
                unit: md.and_then(|m| m.unit.clone()).filter(|u| !u.is_empty()),
                color_table: color_table_info(ds.band_color_table(b + 1), nodata, ds.driver),
                categories: md.map(|m| m.categories.clone()).unwrap_or_default(),
                rat: md.and_then(|m| m.rat.clone()).filter(|rat| !rat.is_empty()),
            }
        })
        .collect();
    RasterInfo {
        driver: ds.driver.name().to_string(),
        size: [r.cols, r.rows],
        band_count: ds.band_count(),
        geo_transform: gt,
        wgs84_extent: raster_wgs84_extent(&crs, &gt, r.cols, r.rows, extent),
        crs: CrsSummary::new(&crs),
        extent,
        bands,
        overviews: Vec::new(),
        metadata: r.metadata.iter().filter(|(k, _)| subdataset_index(k).is_none() && !k.starts_with(INTERNAL)).cloned().collect(),
        subdatasets: subdatasets_from_metadata(&r.metadata),
        geolocation: ds.geolocation.as_ref().map(|g| g.items()).unwrap_or_default(),
    }
}

/// The index and kind (`NAME` or `DESC`) of a `SUBDATASET_N_NAME` metadata key.
fn subdataset_index(key: &str) -> Option<(usize, bool)> {
    let rest = key.strip_prefix("SUBDATASET_")?;
    let (n, kind) = rest.split_once('_')?;
    let is_name = match kind {
        "NAME" => true,
        "DESC" => false,
        _ => return None,
    };
    Some((n.parse().ok()?, is_name))
}

/// The subdatasets a driver listed as GDAL's `SUBDATASET_N_NAME`/`SUBDATASET_N_DESC` metadata.
pub(crate) fn subdatasets_from_metadata(metadata: &[(String, String)]) -> Vec<Subdataset> {
    let mut out: Vec<Subdataset> = Vec::new();
    for (k, v) in metadata {
        let Some((n, is_name)) = subdataset_index(k) else { continue };
        // Indices from a file's metadata: within reason.
        if n == 0 || n > 100_000 {
            continue;
        }
        while out.len() < n {
            out.push(Subdataset { name: String::new(), description: String::new() });
        }
        if is_name {
            out[n - 1].name = v.clone();
        } else {
            out[n - 1].description = v.clone();
        }
    }
    out.retain(|s| !s.name.is_empty());
    out
}

/// What GDAL knows of a band besides its pixels, for its default histogram: a histogram or range
/// stored with the dataset, its block size and the overview approximate statistics use.
fn histogram_context(ds: &RasterDataset, band: usize, path: Option<&str>, lazy: Option<&mut LazyRaster>) -> crate::histogram::BandContext {
    let mut ctx = crate::histogram::BandContext::default();
    let local = path.filter(|p| std::path::Path::new(p).is_file());
    if let Some(p) = local {
        ctx.stored_histogram = crate::histogram::pam_histogram(p, band + 1);
        ctx.stored_range = crate::histogram::stored_range(ds.driver, p, band + 1);
    }
    match lazy {
        Some(l) if l.block_size().is_some() => {
            ctx.block = l.block_size();
            let overviews = l.overviews();
            if ctx.stored_range.is_none()
                && let Some(i) = crate::histogram::sample_overview(l.width(), l.height(), &overviews)
            {
                let (w, h) = overviews[i];
                let options = crate::WindowOptions { bands: vec![band + 1], overview: Some(i) };
                ctx.overview = l.read_window(crate::Window::full(w, h), &options).ok().map(|o| crate::ops::band_f64(&o.raster, 0));
            }
        }
        _ => ctx.block = crate::histogram::driver_block(ds),
    }
    ctx
}

/// Summarizes a raster opened lazily. Only statistics and histograms read the pixels.
pub fn lazy_raster_info(r: &mut LazyRaster, options: &InfoOptions) -> crate::Result<RasterInfo> {
    lazy_raster_info_at(r, options, None)
}

fn lazy_raster_info_at(r: &mut LazyRaster, options: &InfoOptions, path: Option<&str>) -> crate::Result<RasterInfo> {
    let overviews = r.overviews().into_iter().map(|(w, h)| [w, h]).collect();
    // Held in memory whole: summarized as read eagerly (complex bands, geolocation arrays).
    if let Some(ds) = r.dataset() {
        let mut info = raster_info_at(ds, options, path, None);
        info.overviews = overviews;
        return Ok(info);
    }
    if options.histogram {
        let ds = r.read()?;
        let mut info = raster_info_at(&ds, options, path, Some(r));
        info.overviews = overviews;
        return Ok(info);
    }
    if options.statistics {
        // Strip by strip: a large raster is never in memory whole.
        let stats = lazy_band_statistics(r)?;
        let header = r.header();
        let mut info = raster_info_at(&header, &InfoOptions { statistics: false, ..*options }, path, None);
        // A complex band's statistics are those of its real parts, as GDAL's.
        for (band, s) in info.bands.iter_mut().zip(stats.into_iter().step_by(if header.complex { 2 } else { 1 })) {
            band.statistics = s;
        }
        info.overviews = overviews;
        return Ok(info);
    }
    let crs = r.crs();
    let gt = r.geo_transform();
    let extent = corner_extent(&corners(&gt, r.width(), r.height()));
    // Complex bands count once, typed as GDAL types them (`CFloat32`), as for a dataset read whole.
    let part = if r.is_complex() { 2 } else { 1 };
    let data_type = if r.is_complex() { format!("C{}", gdal_type_name(r.data_type())) } else { gdal_type_name(r.data_type()).to_string() };
    let bands = (0..r.band_count() / part)
        .map(|b| {
            let md = r.band_metadata().get(b);
            let (offset, scale) = offset_scale(md);
            let nodata = r.band_nodata(b * part + 1);
            BandInfo {
                band: b + 1,
                data_type: data_type.clone(),
                nodata,
                statistics: None,
                histogram: None,
                description: md.and_then(|m| m.description.clone()),
                metadata: md.map(|m| m.items.clone()).unwrap_or_default(),
                offset,
                scale,
                unit: md.and_then(|m| m.unit.clone()).filter(|u| !u.is_empty()),
                color_table: color_table_info(r.band_color_table(b + 1), nodata, r.driver()),
                categories: md.map(|m| m.categories.clone()).unwrap_or_default(),
                rat: md.and_then(|m| m.rat.clone()).filter(|rat| !rat.is_empty()),
            }
        })
        .collect();
    Ok(RasterInfo {
        driver: r.driver().name().to_string(),
        size: [r.width(), r.height()],
        band_count: r.band_count() / part,
        geo_transform: gt,
        wgs84_extent: raster_wgs84_extent(&crs, &gt, r.width(), r.height(), extent),
        crs: CrsSummary::new(&crs),
        extent,
        bands,
        overviews,
        metadata: r.metadata().into_iter().filter(|(k, _)| subdataset_index(k).is_none() && !k.starts_with(INTERNAL)).collect(),
        subdatasets: subdatasets_from_metadata(&r.metadata()),
        geolocation: Vec::new(),
    })
}

/// Summarizes the dataset at a path. GeoTIFFs (local or remote) are read in place, fetching only
/// their headers unless statistics are asked for; other datasets are read whole.
///
/// ```no_run
/// use terrio::info::{Info, InfoOptions, info_path};
///
/// let summary = info_path("https://example.com/cog.tif", &InfoOptions::default())?;
/// print!("{}", summary.to_text()); // as `terrio info` prints it
/// println!("{}", serde_json::to_string_pretty(&summary).unwrap()); // as `terrio info --json`
/// if let Info::Raster(r) = &summary {
///     println!("{} bands", r.bands.len());
/// }
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn info_path(path: &str, options: &InfoOptions) -> crate::Result<Info> {
    let _asset_scope = crate::stac::AssetReadPolicy::enter_nested(path)?;
    // Judged as `crate::open` judges a dataset of either kind, by its name and first bytes; a point
    // cloud against the allow-list of its kind (`TERRIO_ALLOWED_DRIVERS` alone), as its reader is.
    #[cfg(feature = "pointcloud")]
    let kind = crate::pointcloud::is_point_cloud_path(path).then_some(crate::formats::Kind::PointCloud);
    #[cfg(not(feature = "pointcloud"))]
    let kind = None;
    crate::formats::check_allowed(path, kind)?;
    if let Some(target) = crate::drivers::vector::oapif::service_target(path) {
        #[cfg(remote)]
        return Ok(Info::VectorService(crate::drivers::vector::oapif::info(target)?));
        #[cfg(not(remote))]
        {
            let _ = target;
            return Err(crate::drivers::vector::oapif::transport_required());
        }
    }
    if let Some(target) = crate::drivers::vector::wfs::service_target(path) {
        #[cfg(remote)]
        return Ok(Info::VectorService(crate::drivers::vector::wfs::info(target)?));
        #[cfg(not(remote))]
        {
            let _ = target;
            return Err(crate::Error::disabled("remote"));
        }
    }
    if let Some(result) = crate::catalog::open_lazy(path) {
        return Ok(Info::Raster(Box::new(lazy_raster_info(&mut result?, options)?)));
    }
    if let Some(result) = crate::stac::info(path, options) {
        return result;
    }
    if let Some(v) = shapefile_vector_info(path) {
        return Ok(Info::Vector(v));
    }
    // A feature-service query's server may ignore the ranges the probes below ask for.
    #[cfg(remote)]
    if let Some(result) = crate::dataset::open_remote_vector(path, &Default::default()) {
        return Ok(Info::Vector(vector_info(&result?)));
    }
    if let Some(r) = crate::drivers::open_lazy(path) {
        let mut r = r?;
        // Refused as an open refuses it, before statistics decode it (see `crate::declared`).
        crate::declared::check_lazy(&r)?;
        r.find_sidecar_ovr(path)?;
        return Ok(Info::Raster(Box::new(lazy_raster_info_at(&mut r, options, Some(path))?)));
    }
    #[cfg(feature = "pointcloud")]
    if crate::pointcloud::is_point_cloud_path(path) {
        let mut r = crate::pointcloud::open_points(path)?;
        return Ok(Info::PointCloud(Box::new(crate::pointcloud::info::point_cloud_info(&mut r, options.statistics)?)));
    }
    #[cfg(feature = "gdal")]
    if crate::gdal_backend::strip_prefix(path).is_some() {
        return Ok(info(&crate::open(path)?, options));
    }
    // Tile archives (local or remote) are read in place: rasters by their headers only.
    let loc = crate::vfs::Location::parse(path);
    #[cfg(feature = "tiles")]
    if !matches!(loc, crate::vfs::Location::Zip { .. } | crate::vfs::Location::Subfile { .. })
        && crate::tiles::archive_kind(&loc.file_name()).is_some()
    {
        let archive = crate::tiles::TileArchive::open(path)?;
        if archive.is_vector() {
            return Ok(info(&crate::tiles::archive_dataset(archive, &loc.file_name(), &Default::default())?, options));
        }
        let mut r = LazyRaster::from_tiles(crate::tiles::raster::TileRaster::new(archive, None)?);
        crate::declared::check_lazy(&r)?;
        return Ok(Info::Raster(Box::new(lazy_raster_info(&mut r, options)?)));
    }
    if !matches!(loc, crate::vfs::Location::Zip { .. })
        && let Some(mut r) = LazyRaster::open_tiff(path)?
    {
        return Ok(Info::Raster(Box::new(lazy_raster_info_at(&mut r, options, Some(path))?)));
    }
    #[cfg(feature = "sqlite")]
    if let Some(v) = gpkg_vector_info(path)? {
        return Ok(Info::Vector(v));
    }
    if let Some(v) = osm_vector_info(path)? {
        return Ok(Info::Vector(v));
    }
    // A GeoPackage of rasters only, local or at a URL: its first raster table by its header, as a
    // window read opens it, the others listed.
    #[cfg(feature = "sqlite")]
    if let Some(result) = crate::drivers::gpkg::info_lazy(path) {
        let (mut lazy, subdatasets) = result?;
        lazy.find_sidecar_ovr(path)?;
        let mut info = lazy_raster_info_at(&mut lazy, options, Some(path))?;
        if subdatasets.len() > 1 {
            info.subdatasets = subdatasets.into_iter().map(|(name, description)| Subdataset { name, description }).collect();
        }
        return Ok(Info::Raster(Box::new(info)));
    }
    #[cfg_attr(not(feature = "sqlite"), allow(unused_mut))]
    let mut summary = match crate::open(path)? {
        Dataset::Raster(r) => {
            let mut lazy = LazyRaster::from(r);
            lazy.find_sidecar_ovr(path)?;
            Info::Raster(Box::new(lazy_raster_info_at(&mut lazy, options, Some(path))?))
        }
        Dataset::Vector(v) => Info::Vector(vector_info(&v)),
    };
    // A GeoPackage's raster tables: all of them besides vector layers, or besides the first.
    #[cfg(feature = "sqlite")]
    if crate::formats::extension(path).as_deref() == Some("gpkg")
        && let Ok(local) = crate::vfs::resolve(path)
    {
        let subdatasets: Vec<Subdataset> = crate::drivers::gpkg::subdatasets(local.as_str())
            .into_iter()
            .map(|(name, description)| Subdataset { name, description })
            .collect();
        match &mut summary {
            Info::Vector(v) => v.subdatasets = subdatasets,
            #[cfg(remote)]
            Info::VectorService(_) => {}
            Info::Raster(r) if subdatasets.len() > 1 => r.subdatasets = subdatasets,
            #[cfg(feature = "pointcloud")]
            Info::PointCloud(_) => {}
            Info::Raster(_) => {}
        }
    }
    Ok(summary)
}

/// Computes a band's statistics over its valid pixels. `None` when every pixel is nodata.
pub fn band_statistics(ds: &RasterDataset, band: usize) -> Option<Statistics> {
    let mut acc = StatsAcc::new(ds.band_nodata(band + 1));
    acc.add(ds.raster.band_view(band).as_slice());
    acc.finish()
}

/// Statistics accumulated over pixels given in order (Welford's method): adding a band's pixels
/// whole, or row by row in order, gives the same values.
pub(crate) struct StatsAcc {
    nodata: Option<f64>,
    n: u64,
    min: f64,
    max: f64,
    mean: f64,
    m2: f64,
}

impl StatsAcc {
    pub(crate) fn new(nodata: Option<f64>) -> Self {
        Self { nodata, n: 0, min: f64::INFINITY, max: f64::NEG_INFINITY, mean: 0.0, m2: 0.0 }
    }

    #[inline]
    pub(crate) fn push(&mut self, v: f64) {
        if v.is_nan() || self.nodata.is_some_and(|nd| v == nd) {
            return;
        }
        self.n += 1;
        self.min = self.min.min(v);
        self.max = self.max.max(v);
        let d = v - self.mean;
        self.mean += d / self.n as f64;
        self.m2 += d * (v - self.mean);
    }

    pub(crate) fn add(&mut self, values: &[f64]) {
        for &v in values {
            self.push(v);
        }
    }

    pub(crate) fn finish(&self) -> Option<Statistics> {
        (self.n > 0).then(|| Statistics {
            min: self.min,
            max: self.max,
            mean: self.mean,
            std_dev: (self.m2 / self.n as f64).sqrt(),
            valid_count: self.n,
        })
    }
}

/// Each band's statistics, read from a lazily opened raster a strip of rows at a time, in order,
/// so that only the strip is in memory: the values are those of [`band_statistics`] over the
/// whole raster.
fn lazy_band_statistics(r: &mut LazyRaster) -> crate::Result<Vec<Option<Statistics>>> {
    let (w, h, bands) = (r.width(), r.height(), r.band_count());
    // Whole blocks, about 64 MB of float64 values per strip.
    let block = r.block_size().map_or(256, |(_, bh)| bh.max(1));
    let rows = ((64 << 20) / (8 * w.max(1) * bands.max(1))).max(1).div_ceil(block) * block;
    let mut acc: Vec<StatsAcc> = (0..bands).map(|b| StatsAcc::new(r.band_nodata(b + 1))).collect();
    let mut y = 0;
    while y < h {
        let n = rows.min(h - y);
        let strip = r.read_window(crate::cog::Window::new(0, y, w, n), &crate::cog::WindowOptions::default())?;
        for (b, a) in acc.iter_mut().enumerate() {
            a.add(strip.raster.band_view(b).as_slice());
        }
        y += n;
    }
    Ok(acc.iter().map(StatsAcc::finish).collect())
}

/// Each band's statistics over a sample of its pixels, and the number of pixels sampled: those of the
/// most detailed overview of at most 1024 x 1024 pixels, else of the smallest overview, else one
/// block in every `sqrt(blocks)`. A raster of at most 1024 x 1024 pixels, or without overviews and
/// blocks, is read whole.
pub(crate) fn sampled_band_statistics(r: &mut LazyRaster) -> crate::Result<(Vec<Option<Statistics>>, u64)> {
    use crate::cog::{Window, WindowOptions};
    const SIDE: usize = 1024;
    let (w, h) = (r.width(), r.height());
    let small = |(w, h): (usize, usize)| w <= SIDE && h <= SIDE;
    let sizes = r.overviews();
    // More pixels than a 32-bit `usize` counts, in WebAssembly.
    let area = |(w, h): (usize, usize)| w as u64 * h as u64;
    let levels = || sizes.iter().enumerate().filter(|(_, size)| area(**size) < area((w, h)));
    let overview = levels()
        .filter(|(_, size)| small(**size))
        .max_by_key(|(_, size)| area(**size))
        .or_else(|| levels().min_by_key(|(_, size)| area(**size)));
    let (level, windows) = match (overview, r.block_size()) {
        _ if small((w, h)) => (None, vec![(0, 0, w, h)]),
        (Some((i, &(ow, oh))), _) => (Some(i), (0..oh).step_by(SIDE).map(|y| (0, y, ow, SIDE.min(oh - y))).collect()),
        (None, Some(block)) => (None, crate::histogram::sampled_blocks(w, h, block)),
        (None, None) => (None, vec![(0, 0, w, h)]),
    };
    let mut acc: Vec<StatsAcc> = Vec::new();
    let mut pixels = 0;
    for (x, y, w, h) in windows {
        let read = r.read_window(Window::new(x, y, w, h), &WindowOptions { overview: level, ..Default::default() })?;
        if acc.is_empty() {
            // An overview's nodata value may be its own.
            acc = (1..=read.raster.bands).map(|b| StatsAcc::new(read.band_nodata(b))).collect();
        }
        for (b, a) in acc.iter_mut().enumerate() {
            a.add(read.raster.band_view(b).as_slice());
        }
        pixels += area((w, h));
    }
    // A complex band's statistics are those of its real parts, as GDAL's.
    let part = if r.is_complex() { 2 } else { 1 };
    Ok((acc.iter().step_by(part).map(StatsAcc::finish).collect(), pixels))
}

/// GDAL's name for a data type.
pub fn gdal_type_name(t: crate::raster::DataType) -> &'static str {
    use crate::raster::DataType as T;
    match t {
        T::U8 => "Byte",
        T::I8 => "Int8",
        T::U16 => "UInt16",
        T::I16 => "Int16",
        T::U32 => "UInt32",
        T::I32 => "Int32",
        T::U64 => "UInt64",
        T::I64 => "Int64",
        T::F32 => "Float32",
        T::F64 => "Float64",
    }
}

/// Summarizes a vector dataset.
pub fn vector_info(ds: &VectorDataset) -> VectorInfo {
    // LIBKML reports a container's bounds, which take in its nested containers' features too.
    let kml = matches!(ds.driver, crate::formats::VectorDriver::KML | crate::formats::VectorDriver::KMZ);
    let extent = |l: &crate::vector::Layer| match (&l.extent, kml) {
        (Some(b), true) => Some((b.min_x, b.min_y, b.max_x, b.max_y)),
        _ => crate::vector::layer_extent(l),
    };
    let layers = ds.layers.iter().map(|l| layer_info(l, l.len(), crate::vector::geometry_type_name(l), extent(l))).collect();
    VectorInfo { driver: ds.driver.name().to_string(), layers, subdatasets: Vec::new() }
}

/// Summarizes a layer, given its feature count, geometry type name and extent.
fn layer_info(l: &crate::vector::Layer, feature_count: usize, geometry_type: String, extent: Option<(f64, f64, f64, f64)>) -> LayerInfo {
    let crs = SpatialRef::from_layer(l);
    LayerInfo {
        name: l.name.clone(),
        geometry_type,
        feature_count,
        crs: CrsSummary::new(&crs),
        extent: extent.map(|b| [b.0, b.1, b.2, b.3]),
        fields: l
            .schema
            .fields()
            .iter()
            .map(|f| FieldInfo { name: f.name.clone(), field_type: f.field_type.as_str().to_string() })
            .collect(),
    }
}

/// Summarizes a shapefile, local or at a URL, from the headers of its files, as GDAL 3.13.3's
/// `ogrinfo -so` does (see [`crate::drivers::vector::shapefile::Summary`]). `None` for another
/// path, and for a shapefile that is read whole instead, whatever stopped its summary: the read
/// reports it.
fn shapefile_vector_info(path: &str) -> Option<VectorInfo> {
    use crate::drivers::vector::shapefile;
    use crate::formats::VectorDriver;
    let summary = if matches!(crate::vfs::Location::parse(path), crate::vfs::Location::Local(_)) {
        if VectorDriver::for_extension(path) != Some(VectorDriver::Shapefile) || !std::path::Path::new(path).is_file() {
            return None;
        }
        shapefile::summary(path)
    } else {
        // `shapefile_remote::target` judges a URL by its file name (without its query), before
        // any request.
        #[cfg(remote)]
        let summary = crate::drivers::vector::shapefile_remote::summary(path);
        #[cfg(not(remote))]
        let summary = Ok(None);
        summary
    };
    let s = summary.ok().flatten()?;
    let layers = vec![layer_info(&s.layer, s.feature_count, s.geometry_type, s.extent)];
    Some(VectorInfo { driver: VectorDriver::Shapefile.name().to_string(), layers, subdatasets: Vec::new() })
}

/// Summarizes the vector layers of a local GeoPackage without reading their attributes. `None`
/// when it is not a local GeoPackage file with vector layers.
#[cfg(feature = "sqlite")]
fn gpkg_vector_info(path: &str) -> crate::Result<Option<VectorInfo>> {
    if crate::formats::extension(path).as_deref() != Some("gpkg")
        || !matches!(crate::vfs::Location::parse(path), crate::vfs::Location::Local(_))
        || !std::path::Path::new(path).is_file()
    {
        return Ok(None);
    }
    let Some((layers, rasters)) = crate::drivers::vector::gpkg_read::summarize(path)? else { return Ok(None) };
    let layers = layers.into_iter().map(|s| layer_info(&s.layer, s.feature_count, s.geometry_type, s.extent)).collect();
    // The raster tables, as `drivers::gpkg::subdatasets` names them.
    let subdatasets = rasters
        .into_iter()
        .map(|c| {
            let desc = if c.description.is_empty() { c.name.clone() } else { c.description.clone() };
            Subdataset { name: format!("GPKG:{path}:{}", c.name), description: format!("{} - {desc}", c.name) }
        })
        .collect();
    Ok(Some(VectorInfo { driver: crate::formats::VectorDriver::GPKG.name().to_string(), layers, subdatasets }))
}

/// Summarizes the layers of a local OpenStreetMap PBF file sorted by type then id a block at a
/// time, as [`vector_info`] summarizes them read whole. `None` for other files.
#[cfg(all(feature = "osm", not(target_family = "wasm")))]
fn osm_vector_info(path: &str) -> crate::Result<Option<VectorInfo>> {
    use crate::drivers::vector::osm;
    if crate::formats::extension(path).as_deref() != Some("pbf")
        || crate::formats::VectorDriver::for_extension(path) != Some(crate::formats::VectorDriver::OSM)
        || !matches!(crate::vfs::Location::parse(path), crate::vfs::Location::Local(_))
        || !std::path::Path::new(path).is_file()
    {
        return Ok(None);
    }
    let mut file = std::fs::File::open(path)?;
    if !osm::is_sorted_pbf(&mut file) {
        return Ok(None);
    }
    let schemas = osm::layer_schemas();
    /// What a layer's summary needs of its features.
    #[derive(Clone, Default)]
    struct Acc {
        count: usize,
        extent: Option<(f64, f64, f64, f64)>,
        geometries: usize,
        /// One of the first 100 geometries has Z coordinates.
        has_z: bool,
    }
    let mut acc = vec![Acc::default(); schemas.len()];
    let read = osm::read_sorted_pbf(&mut file, [true; 5], &mut |l, features| {
        let a = &mut acc[l];
        a.count += features.len();
        let boxes = features.iter().filter_map(|f| f.geometry.as_ref()?.bbox()).map(|b| (b.min_x, b.min_y, b.max_x, b.max_y));
        a.extent = crate::vector::extent_of(a.extent.into_iter().chain(boxes));
        for g in features.iter().filter_map(|f| f.geometry.as_ref()) {
            if a.geometries < 100 {
                a.has_z |= crate::vector::geometry_has_z(g);
            }
            a.geometries += 1;
        }
        Ok(())
    });
    match read {
        // A file not sorted as its header says is summarized read whole.
        Err(e) if osm::is_unsorted(&e) => return Ok(None),
        r => r?,
    };
    let layers = schemas
        .iter()
        .zip(acc)
        .map(|(l, a)| {
            let types = l.geom_type.into_iter().take(usize::from(a.geometries > 0));
            layer_info(l, a.count, crate::vector::geometry_type_name_of(l.geom_type, types, a.has_z, false), a.extent)
        })
        .collect();
    Ok(Some(VectorInfo { driver: crate::formats::VectorDriver::OSM.name().to_string(), layers, subdatasets: Vec::new() }))
}

#[cfg(any(not(feature = "osm"), target_family = "wasm"))]
fn osm_vector_info(_path: &str) -> crate::Result<Option<VectorInfo>> {
    Ok(None)
}

/// Whether a geotransform has no rotation terms: its grid is north-up or south-up.
fn is_axis_aligned(gt: &[f64; 6]) -> bool {
    gt[2] == 0.0 && gt[4] == 0.0
}

/// The four corners of a raster's grid under its geotransform.
fn corners(gt: &[f64; 6], cols: usize, rows: usize) -> [(f64, f64); 4] {
    let (w, h) = (cols as f64, rows as f64);
    [(0.0, 0.0), (w, 0.0), (w, h), (0.0, h)].map(|(p, l)| (gt[0] + p * gt[1] + l * gt[2], gt[3] + p * gt[4] + l * gt[5]))
}

/// The bounds `[min_x, min_y, max_x, max_y]` of the corners of a raster's grid.
fn corner_extent(corners: &[(f64, f64); 4]) -> [f64; 4] {
    corners.iter().fold([f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY], |e, &(x, y)| {
        [e[0].min(x), e[1].min(y), e[2].max(x), e[3].max(y)]
    })
}

/// The WGS 84 bounds of a raster: of its extent when north-up or south-up, and of its four
/// corners when rotated, whose axis-aligned extent reaches beyond the grid.
fn raster_wgs84_extent(crs: &SpatialRef, gt: &[f64; 6], cols: usize, rows: usize, extent: [f64; 4]) -> Option<[f64; 4]> {
    if is_axis_aligned(gt) || crs.is_unknown() {
        return wgs84_extent(crs, extent);
    }
    let t = Transformer::new(crs, &SpatialRef::from_epsg(4326).ok()?).ok()?;
    let mut points = corners(gt, cols, rows);
    for p in &mut points {
        *p = t.transform(p.0, p.1).ok()?;
    }
    Some(corner_extent(&points))
}

fn wgs84_extent(crs: &SpatialRef, e: [f64; 4]) -> Option<[f64; 4]> {
    if crs.is_unknown() {
        return None;
    }
    let wgs84 = SpatialRef::from_epsg(4326).ok()?;
    let t = Transformer::new(crs, &wgs84).ok()?;
    let b = t.transform_bounds((e[0], e[1], e[2], e[3])).ok()?;
    Some([b.0, b.1, b.2, b.3])
}

impl Info {
    /// The summary as text, in the spirit of `gdalinfo` / `ogrinfo`.
    pub fn to_text(&self) -> String {
        let mut s = String::new();
        match self {
            Info::Raster(r) => {
                let _ = writeln!(s, "Driver: {}", r.driver);
                let _ = writeln!(s, "Size: {} x {}, {} band(s)", r.size[0], r.size[1], r.band_count);
                let _ = writeln!(s, "CRS: {}", r.crs.line());
                let g = r.geo_transform;
                let _ = writeln!(s, "Origin: ({}, {})", g[0], g[3]);
                if is_axis_aligned(&g) {
                    let _ = writeln!(s, "Pixel size: ({}, {})", g[1], g[5]);
                } else {
                    let _ = writeln!(s, "Geotransform: ({}, {}, {}, {}, {}, {})", g[0], g[1], g[2], g[3], g[4], g[5]);
                }
                let _ = writeln!(s, "Extent: {}", fmt_box(&r.extent));
                if let Some(w) = &r.wgs84_extent {
                    let _ = writeln!(s, "WGS 84 extent: {}", fmt_box(w));
                }
                if !r.overviews.is_empty() {
                    let sizes: Vec<String> = r.overviews.iter().map(|[w, h]| format!("{w}x{h}")).collect();
                    let _ = writeln!(s, "Overviews: {}", sizes.join(", "));
                }
                for (k, v) in &r.metadata {
                    let _ = writeln!(s, "Metadata: {k}={v}");
                }
                write_subdatasets(&mut s, &r.subdatasets);
                if !r.geolocation.is_empty() {
                    let _ = writeln!(s, "Geolocation:");
                    for (k, v) in &r.geolocation {
                        let _ = writeln!(s, "  {k}={v}");
                    }
                }
                for b in &r.bands {
                    let _ = write!(s, "Band {}: {}", b.band, b.data_type);
                    if let Some(nd) = b.nodata {
                        let _ = write!(s, ", nodata={nd}");
                    }
                    let _ = writeln!(s);
                    if let Some(d) = &b.description {
                        let _ = writeln!(s, "  Description = {d}");
                    }
                    if let (Some(offset), Some(scale)) = (b.offset, b.scale) {
                        let _ = writeln!(s, "  Offset: {offset}, Scale: {scale}");
                    }
                    if let Some(unit) = &b.unit {
                        let _ = writeln!(s, "  Unit Type: {unit}");
                    }
                    for (k, v) in &b.metadata {
                        let _ = writeln!(s, "  Metadata: {k}={v}");
                    }
                    if let Some(st) = &b.statistics {
                        let _ = writeln!(
                            s,
                            "  min={} max={} mean={:.6} std_dev={:.6} valid={}",
                            st.min, st.max, st.mean, st.std_dev, st.valid_count
                        );
                    }
                    if let Some(h) = &b.histogram {
                        s.push_str(&h.to_text());
                    }
                    if let Some(ct) = &b.color_table {
                        let _ = writeln!(s, "  Color Table ({} with {} entries)", ct.palette, ct.count);
                    }
                    if !b.categories.is_empty() {
                        let _ = writeln!(s, "  Categories: {}", b.categories.join(", "));
                    }
                    if let Some(rat) = &b.rat {
                        let _ = writeln!(s, "  RAT: {} ({} columns, {} rows)", rat.table_type.as_str(), rat.columns.len(), rat.rows.len());
                    }
                }
            }
            #[cfg(feature = "pointcloud")]
            Info::PointCloud(p) => s.push_str(&p.to_text()),
            #[cfg(remote)]
            Info::VectorService(v) => s.push_str(&v.to_text()),
            Info::Vector(v) => {
                let _ = writeln!(s, "Driver: {}", v.driver);
                for l in &v.layers {
                    let _ = writeln!(s, "\nLayer: {}", l.name);
                    let _ = writeln!(s, "Geometry: {}", l.geometry_type);
                    let _ = writeln!(s, "Features: {}", l.feature_count);
                    let _ = writeln!(s, "CRS: {}", l.crs.line());
                    if let Some(e) = &l.extent {
                        let _ = writeln!(s, "Extent: {}", fmt_box(e));
                    }
                    for f in &l.fields {
                        let _ = writeln!(s, "  {}: {}", f.name, f.field_type);
                    }
                }
                if !v.subdatasets.is_empty() {
                    let _ = writeln!(s);
                }
                write_subdatasets(&mut s, &v.subdatasets);
            }
        }
        s
    }
}

fn write_subdatasets(s: &mut String, subdatasets: &[Subdataset]) {
    if subdatasets.is_empty() {
        return;
    }
    let _ = writeln!(s, "Subdatasets:");
    for (i, d) in subdatasets.iter().enumerate() {
        let _ = writeln!(s, "  SUBDATASET_{}_NAME={}", i + 1, d.name);
        let _ = writeln!(s, "  SUBDATASET_{}_DESC={}", i + 1, d.description);
    }
}

fn fmt_box(b: &[f64; 4]) -> String {
    format!("({}, {}) - ({}, {})", b[0], b[1], b[2], b[3])
}

#[cfg(test)]
mod subdataset_tests {
    use super::*;

    /// Reference GDAL 3.13.3: malformed metadata indices are ignored, and names are ordered.
    #[test]
    fn metadata_subdataset_indices_are_fallible_and_bounded() {
        let metadata = vec![
            ("SUBDATASET_2_NAME".into(), "two".into()),
            ("SUBDATASET_+1_NAME".into(), "one".into()),
            ("SUBDATASET_²_NAME".into(), "invalid".into()),
            ("SUBDATASET_١_NAME".into(), "invalid".into()),
            (format!("SUBDATASET_{}_NAME", "9".repeat(6000)), "invalid".into()),
            (format!("SUBDATASET_{}3_NAME", "0".repeat(6000)), "three".into()),
            ("SUBDATASET_0_NAME".into(), "invalid".into()),
            ("SUBDATASET_100000_NAME".into(), "last".into()),
            ("SUBDATASET_100001_NAME".into(), "invalid".into()),
            ("SUBDATASET_1_DESC".into(), "description".into()),
        ];
        let listed = subdatasets_from_metadata(&metadata);
        assert_eq!(listed.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["one", "two", "three", "last"]);
        assert_eq!(listed[0].description, "description");
    }

    #[test]
    fn empty_duplicate_subdataset_names_remove_prior_names() {
        let metadata = [("SUBDATASET_1_NAME", "first"), ("SUBDATASET_2_NAME", "two"), ("SUBDATASET_1_NAME", "")]
            .map(|(key, value)| (key.into(), value.into()));
        assert_eq!(subdatasets_from_metadata(&metadata).iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["two"]);
    }
}
