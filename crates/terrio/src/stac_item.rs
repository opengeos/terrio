// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Written to match the behavior of:
//   rio-stac (https://github.com/developmentseed/rio-stac):
//     rio_stac/stac.py
// No code is translated from these sources.

//! STAC Items describing rasters, as rio-stac creates them ([`create_stac_raster`]), and point clouds
//! (`create_stac_pointcloud`). [`stac_item`] takes an open raster, and [`write_stac_raster`] and
//! `write_stac_pointcloud` write the item beside its data.
//!
//! Items follow STAC 1.1. The fields of its extensions are added on request: the projection 2.0
//! one, for rasters the raster 2.0 and EO 2.0 ones, and for point clouds the pointcloud 2.0 one,
//! each declared only when its fields are present. Every pixel is read for the statistics of
//! `bands`, and every point for those of the pointcloud extension, but only the header without
//! them ([`StacItemOptions::statistics`]).

use crate::cog::LazyRaster;
use crate::crs::{SpatialRef, Transformer};
use crate::drivers::vector::datetime::{format_date, format_datetime, parse_date, parse_datetime};
use crate::formats::RasterDriver;
use crate::info::{InfoOptions, RasterInfo, lazy_raster_info, sampled_band_statistics};
use crate::vfs::Location;
use crate::vsi::redact_diagnostic_location;
use crate::{Error, Result};
use serde_json::{Map, Value, json};

/// The STAC version of the items.
pub const STAC_VERSION: &str = "1.1.0";
const PROJECTION: &str = "https://stac-extensions.github.io/projection/v2.0.0/schema.json";
const RASTER: &str = "https://stac-extensions.github.io/raster/v2.0.0/schema.json";
const EO: &str = "https://stac-extensions.github.io/eo/v2.0.0/schema.json";
const CLASSIFICATION: &str = "https://stac-extensions.github.io/classification/v2.0.0/schema.json";
const POINTCLOUD: &str = "https://stac-extensions.github.io/pointcloud/v2.0.0/schema.json";

/// How far, in degrees, a longitude may pass the antimeridian by rounding alone.
const LON_EPS: f64 = 1e-9;

const MAX_DENSIFY: usize = 10_000;

/// Which pixels or points the statistics of an item are computed from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ItemStatistics {
    /// All of them, which reads the whole dataset: for data whose values are measurements, such as
    /// elevations.
    #[default]
    Exact,
    /// A sample of a raster's pixels: those of a small overview, else of blocks spread over it. The
    /// minimum and maximum may be missed. Enough to display imagery. Not for point clouds.
    Sample,
    /// None: the item has no statistics, and only the header is read.
    None,
}

impl std::str::FromStr for ItemStatistics {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "exact" => Ok(Self::Exact),
            "sample" => Ok(Self::Sample),
            "none" => Ok(Self::None),
            _ => Err(Error::InvalidArgument(format!("unknown statistics '{s}': exact, sample or none"))),
        }
    }
}

/// Options for [`create_stac_raster`] and `create_stac_pointcloud`.
#[derive(Debug, Clone)]
pub struct StacItemOptions {
    /// The item's id. By default, the file name without its extension.
    pub id: Option<String>,
    /// The acquisition time: an RFC 3339 date-time, a date, or a `start/end` interval. A time
    /// without an offset is UTC. By default, the file's `ACQUISITIONDATETIME` (GDAL's `IMAGERY`
    /// metadata domain) or its `TIFFTAG_DATETIME`, for a point cloud the GPS times of its points
    /// (when a COPC header or the statistics give them, as dates) or its header's creation date;
    /// without any, creating the item fails.
    pub datetime: Option<String>,
    /// The first time of an interval, given with `end_datetime`. `datetime` is then one time that
    /// stands for the interval, null in the item when it is not given: the times that the file
    /// records are not used.
    pub start_datetime: Option<String>,
    /// The last time of the interval that `start_datetime` begins.
    pub end_datetime: Option<String>,
    /// The id of the collection the item belongs to.
    pub collection: Option<String>,
    /// The href of the collection's link. By default, the collection's id, as in rio-stac.
    pub collection_url: Option<String>,
    /// Properties added to the item's, replacing those of the same name. The item's times are
    /// given by `datetime` instead.
    pub properties: Map<String, Value>,
    /// The CRS of the coordinates, in place of the one that the dataset has, if any. Nothing is
    /// reprojected. For a dataset with none or a wrong one.
    pub assign_srs: Option<SpatialRef>,
    /// Adds the projection extension's fields: the CRS, and the grid or bounds in it.
    pub projection: bool,
    /// Adds the raster extension's fields to the bands of a raster: scale, offset and sampling.
    pub raster: bool,
    /// Adds the EO extension's fields to a raster: the bands' common names and the cloud cover.
    pub eo: bool,
    /// Adds the pointcloud extension's fields to a point cloud: its point count, dimensions and
    /// statistics. Without it, `statistics` has no effect and only the header is read.
    pub pointcloud: bool,
    /// Adds the classification extension's fields to a point cloud: the points of each class, for
    /// which every point is read.
    pub classification: bool,
    /// Schema URLs of further extensions, such as those of `properties`.
    pub extensions: Vec<String>,
    /// The key of the dataset's asset.
    pub asset_name: String,
    /// The asset's href. By default, the dataset's location (relative to the item when
    /// [`write_stac_raster`] writes it).
    pub asset_href: Option<String>,
    /// The asset's media type. By default, that of the dataset's format, when it has one.
    pub asset_media_type: Option<String>,
    /// The asset's roles.
    pub asset_roles: Vec<String>,
    /// The statistics of each band, or with `pointcloud` of each dimension.
    pub statistics: ItemStatistics,
    /// Points added along each edge of the footprint, which follow edges that are curved in
    /// longitude and latitude; 10,000 at most. None are added in a geographic CRS, whose edges are
    /// straight.
    pub densify: usize,
    /// Decimals to round the footprint's and bounding box's coordinates to.
    pub precision: Option<u8>,
}

impl StacItemOptions {
    /// Whether every point of a point cloud is read.
    #[cfg(feature = "pointcloud")]
    pub(crate) fn reads_points(&self) -> bool {
        self.statistics == ItemStatistics::Exact && (self.pointcloud || self.classification)
    }
}

impl Default for StacItemOptions {
    fn default() -> Self {
        Self {
            id: None,
            datetime: None,
            start_datetime: None,
            end_datetime: None,
            collection: None,
            collection_url: None,
            properties: Map::new(),
            assign_srs: None,
            projection: false,
            raster: false,
            eo: false,
            pointcloud: false,
            classification: false,
            extensions: Vec::new(),
            asset_name: "data".into(),
            asset_href: None,
            asset_media_type: None,
            asset_roles: vec!["data".into()],
            statistics: ItemStatistics::default(),
            densify: 0,
            precision: None,
        }
    }
}

/// Creates the STAC Item of the raster at `path`, local or remote.
///
/// ```no_run
/// use terrio::stac_item::{StacItemOptions, create_stac_raster};
///
/// let options = StacItemOptions { datetime: Some("2024-06-01T10:30:00Z".into()), ..Default::default() };
/// let item = create_stac_raster("https://example.com/scene.tif", &options)?;
/// println!("{}", serde_json::to_string_pretty(&item).unwrap());
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn create_stac_raster(path: &str, options: &StacItemOptions) -> Result<Value> {
    #[cfg(feature = "pointcloud")]
    if crate::pointcloud::is_point_cloud_path(path) {
        let shown = redact_diagnostic_location(path);
        return Err(Error::InvalidArgument(format!("'{shown}' is a point cloud, not a raster: use 'stac pointcloud'")));
    }
    let mut raster = LazyRaster::open(path)?;
    let mut options = options.clone();
    if options.asset_media_type.is_none() && raster.driver() == RasterDriver::GTiff && is_cog(&mut raster, path) {
        options.asset_media_type = Some("image/tiff; application=geotiff; profile=cloud-optimized".into());
    }
    stac_item(&mut raster, path, &options)
}

/// Creates the STAC Item of the point cloud at `path` (LAS, LAZ, COPC, EPT, PLY or E57), local or
/// remote.
#[cfg(feature = "pointcloud")]
#[cfg_attr(docsrs, doc(cfg(feature = "pointcloud")))]
pub fn create_stac_pointcloud(path: &str, options: &StacItemOptions) -> Result<Value> {
    if !crate::pointcloud::is_point_cloud_path(path) {
        let shown = redact_diagnostic_location(path);
        return Err(Error::InvalidArgument(format!(
            "'{shown}' is not named as a point cloud (.las, .laz, .ply, .e57 or ept.json): use 'stac raster' for a raster"
        )));
    }
    point_cloud_stac_item(&mut crate::pointcloud::open_points(path)?, path, options)
}

/// [`create_stac_raster`], written to the local file `output`. A local raster is linked relative
/// to the folder of `output`, unless [`StacItemOptions::asset_href`] is given.
pub fn write_stac_raster(path: &str, output: &str, options: &StacItemOptions) -> Result<Value> {
    write(path, output, options, create_stac_raster)
}

/// [`create_stac_pointcloud`], written as [`write_stac_raster`] does.
#[cfg(feature = "pointcloud")]
#[cfg_attr(docsrs, doc(cfg(feature = "pointcloud")))]
pub fn write_stac_pointcloud(path: &str, output: &str, options: &StacItemOptions) -> Result<Value> {
    write(path, output, options, create_stac_pointcloud)
}

fn write(path: &str, output: &str, options: &StacItemOptions, create: fn(&str, &StacItemOptions) -> Result<Value>) -> Result<Value> {
    let shown = redact_diagnostic_location(output);
    let Location::Local(output_path) = Location::parse(output) else {
        return Err(Error::Unsupported(format!("'{shown}': a STAC item is written to a local file")));
    };
    let output_path = crate::relative_link::resolve_output(&output_path)?;
    let mut options = options.clone();
    if Outputs::new(std::slice::from_ref(&output_path))?.overwrite(path) {
        return Err(Error::InvalidArgument(format!("'{shown}': {OVERWRITES}")));
    }
    link_from(output_path.parent().unwrap_or(std::path::Path::new("")), path, &mut options);
    let item = create(path, &options)?;
    let mut text = serde_json::to_vec_pretty(&item).map_err(|e| Error::InvalidData(e.to_string()))?;
    text.push(b'\n');
    write_whole(&output_path, &text, true)?;
    Ok(item)
}

pub(crate) const OVERWRITES: &str = "the output would overwrite the input or a file in it";

/// The files to write, to compare with the datasets, of which there can be as many.
pub(crate) struct Outputs {
    /// Where each is, or will be, with symbolic links followed.
    targets: Vec<std::path::PathBuf>,
    /// The sizes of those that exist, which only files of the same size can be.
    existing: Vec<(std::path::PathBuf, u64)>,
}

impl Outputs {
    pub(crate) fn new(outputs: &[std::path::PathBuf]) -> Result<Self> {
        let targets = outputs.iter().map(|p| crate::relative_link::resolve_output(&link_target(p))).collect::<Result<Vec<_>>>()?;
        let existing = targets.iter().filter_map(|p| Some((p.clone(), std::fs::metadata(p).ok()?.len()))).collect();
        Ok(Self { targets, existing })
    }

    /// The index of an output that is the same file as one before it.
    pub(crate) fn repeated(&self) -> Option<usize> {
        let mut seen = std::collections::HashSet::new();
        self.targets.iter().position(|target| !seen.insert(target))
    }

    /// Whether writing them would replace the dataset at `path`, also where that names a part of it
    /// (`/vsisubfile/`, `/vsizip/`, a subdataset), or a file in its folder, such as the metadata of a
    /// Zarr store.
    pub(crate) fn overwrite(&self, path: &str) -> bool {
        let location = Location::parse(&asset_location(path));
        let Location::Local(input) = location.backing() else { return false };
        [Some(input.as_path()), crate::ops::subdataset_file(input)].into_iter().flatten().any(|input| match std::fs::metadata(input) {
            Ok(m) if m.is_dir() => {
                std::fs::canonicalize(input).is_ok_and(|folder| self.targets.iter().any(|target| target.starts_with(&folder)))
            }
            Ok(m) => self.existing.iter().any(|(output, size)| *size == m.len() && crate::ops::same_literal_file(input, output)),
            Err(_) => false,
        })
    }
}

/// The file that the symbolic link `path` leads to, which need not exist, or `path` itself.
fn link_target(path: &std::path::Path) -> std::path::PathBuf {
    let mut path = path.to_path_buf();
    // As many as Linux follows.
    for _ in 0..40 {
        let Ok(target) = std::fs::read_link(&path) else { break };
        path = path.parent().unwrap_or(std::path::Path::new("")).join(target);
    }
    path
}

/// Writes a file whole or not at all, so that a failure leaves the one it replaces as it was. Without
/// `overwrite`, one that was created since the caller looked is not replaced either, except within a
/// moment on file systems without hard links. What is not a regular file, such as `/dev/stdout`, is
/// written in place.
pub(crate) fn write_whole(path: &std::path::Path, bytes: &[u8], overwrite: bool) -> Result<()> {
    use std::io::ErrorKind::{AlreadyExists, NotFound};
    let found = std::fs::metadata(path);
    if found.as_ref().is_ok_and(|m| !m.is_file()) {
        return Ok(std::fs::write(path, bytes)?);
    }
    // A symbolic link to a file that does not exist yet.
    if found.is_err_and(|e| e.kind() == NotFound)
        && let Ok(target) = std::fs::read_link(path)
    {
        return write_whole(&path.parent().unwrap_or(std::path::Path::new("")).join(target), bytes, overwrite);
    }
    let write = |replace| crate::vsi::write_local_atomic_with_replace(path, replace, |file| Ok(std::io::Write::write_all(file, bytes)?));
    match write(overwrite) {
        Err(Error::Io(e)) if !overwrite && e.kind() == AlreadyExists => Err(Error::InvalidArgument(format!(
            "'{}' was created while the datasets were read: overwrite (--overwrite) to replace it",
            crate::vfs::shown_local_path(&path.to_string_lossy())
        ))),
        // Some file systems have no hard links, which are what does not replace a file. On those, one
        // created between this look and the renaming is replaced.
        Err(Error::Io(_)) if !overwrite && !path.exists() => write(true),
        result => result,
    }
}

/// Links a local dataset relative to `folder`, where its item is written, unless `options` give its
/// href.
pub(crate) fn link_from(folder: &std::path::Path, path: &str, options: &mut StacItemOptions) {
    if options.asset_href.is_none()
        && let Location::Local(input) = Location::parse(&asset_location(path))
        && let Ok(input) = std::fs::canonicalize(input)
    {
        options.asset_href = Some(forward_slashes(crate::relative_link::relative(&input, folder)));
    }
}

/// Whether a GeoTIFF is a valid COG. The validator also accepts small images in strips, which are
/// not called COGs here unless they declare the layout.
fn is_cog(raster: &mut LazyRaster, path: &str) -> bool {
    let tiled = raster.block_alignment().is_some();
    crate::validate_cog_with_options(path, &Default::default()).is_ok_and(|v| v.is_valid && (tiled || v.structural_metadata.is_some()))
}

/// What an item says of a dataset, gathered from its reader.
pub(crate) struct Described {
    /// The item's properties, its times included, with the fields of every extension: those not
    /// asked for are left out of the item.
    pub properties: Map<String, Value>,
    pub bands: Option<Vec<Value>>,
    pub media_type: Option<&'static str>,
    /// The geotransform and size that place the dataset, when something does.
    pub grid: Option<([f64; 6], [usize; 2])>,
    pub crs: SpatialRef,
}

/// Creates the STAC Item of an open raster whose location is `location`, which gives the item's
/// default id and asset href.
pub fn stac_item(raster: &mut LazyRaster, location: &str, options: &StacItemOptions) -> Result<Value> {
    check(options)?;
    if options.pointcloud || options.classification {
        return Err(Error::InvalidArgument("the pointcloud and classification extensions are not for rasters".into()));
    }
    let mut properties = times(options, "raster", || {
        let recorded = |(key, domain)| raster.metadata_item(key, domain).and_then(|v| instant(&v));
        [("ACQUISITIONDATETIME", "IMAGERY"), ("TIFFTAG_DATETIME", "")].into_iter().find_map(recorded).map(|t| (t, None))
    })?;
    let exact = options.statistics == ItemStatistics::Exact;
    let mut info = lazy_raster_info(raster, &InfoOptions { statistics: exact, histogram: false })?;
    let mut pixels = info.size[0] as u64 * info.size[1] as u64;
    if options.statistics == ItemStatistics::Sample {
        let (statistics, sampled) = sampled_band_statistics(raster)?;
        info.bands.iter_mut().zip(statistics).for_each(|(band, s)| band.statistics = s);
        pixels = sampled;
    }
    let header = raster.header();
    let crs = options.assign_srs.clone().unwrap_or_else(|| raster.crs());
    let placed = raster.has_geo_transform();

    crs_properties(&mut properties, &crs);
    properties.insert("proj:shape".into(), json!([info.size[1], info.size[0]]));
    if placed {
        let gt = info.geo_transform;
        properties.insert("proj:bbox".into(), json!(info.extent));
        properties.insert("proj:transform".into(), json!([gt[1], gt[2], gt[0], gt[4], gt[5], gt[3]]));
    }
    if let Some(cover) = raster.metadata_item("CLOUDCOVER", "IMAGERY").and_then(|c| c.trim().parse::<f64>().ok())
        && (0.0..=100.0).contains(&cover)
    {
        properties.insert("eo:cloud_cover".into(), json!(cover));
    }
    let sampling = raster.metadata_item("AREA_OR_POINT", "");
    let bands: Vec<Value> =
        (0..info.bands.len()).map(|b| band(&info, b, pixels, sampling.as_deref(), header.band_color_interp(b + 1))).collect();
    let described = Described {
        properties,
        bands: Some(bands),
        media_type: media_type(raster.driver(), placed),
        grid: placed.then_some((info.geo_transform, info.size)),
        crs,
    };
    assemble(described, location, options)
}

/// Creates the STAC Item of an open point cloud whose location is `location`, which gives the
/// item's default id and asset href. Its geometry is that of its horizontal bounds; its heights
/// are in `proj:bbox`, of the projection extension.
#[cfg(feature = "pointcloud")]
#[cfg_attr(docsrs, doc(cfg(feature = "pointcloud")))]
pub fn point_cloud_stac_item(reader: &mut crate::pointcloud::PointCloudReader, location: &str, options: &StacItemOptions) -> Result<Value> {
    check(options)?;
    if options.raster || options.eo {
        return Err(Error::InvalidArgument("the raster and EO extensions are not for point clouds".into()));
    }
    if reader.format_name() == "VPC" {
        let shown = redact_diagnostic_location(location);
        return Err(Error::Unsupported(format!("'{shown}' is itself a collection of STAC items: give one of its tiles")));
    }
    assemble(crate::pointcloud::stac_item::describe(reader, options)?, location, options)
}

/// Refuses options that contradict each other, before anything is read.
pub(crate) fn check(options: &StacItemOptions) -> Result<()> {
    for key in ["datetime", "start_datetime", "end_datetime"] {
        if options.properties.contains_key(key) {
            return Err(Error::InvalidArgument(format!(
                "give the item's time as its datetime (or start/end), not as the property '{key}'"
            )));
        }
    }
    if options.collection_url.is_some() && options.collection.is_none() {
        return Err(Error::InvalidArgument("a collection URL needs the collection's id".into()));
    }
    if options.densify > MAX_DENSIFY {
        return Err(Error::InvalidArgument(format!("at most {MAX_DENSIFY} points are added along each edge of a footprint")));
    }
    Ok(())
}

/// The item of a described dataset.
fn assemble(described: Described, location: &str, options: &StacItemOptions) -> Result<Value> {
    let asset_location = asset_location(location);
    let id = options.id.clone().unwrap_or_else(|| file_stem(&asset_location));
    let href = options.asset_href.clone().unwrap_or_else(|| forward_slashes(asset_location));
    for (what, value) in [("id", &id), ("asset name", &options.asset_name), ("asset href", &href)] {
        if value.is_empty() {
            return Err(Error::InvalidArgument(format!("the item's {what} is empty: give one")));
        }
    }
    if options.asset_href.is_none() && href.contains("://") && href.contains('?') {
        crate::warnings::warn(format!(
            "STAC: the item links '{}' with the query of its URL, which may hold an access token and is written into the output item: give the asset's href for another link",
            redact_diagnostic_location(location)
        ));
    }
    let Described { mut properties, mut bands, media_type, grid, crs } = described;
    let known = [
        ("proj:", PROJECTION, options.projection),
        ("raster:", RASTER, options.raster),
        ("eo:", EO, options.eo),
        ("pc:", POINTCLOUD, options.pointcloud),
        ("classification:", CLASSIFICATION, options.classification),
    ];
    let mut extensions = Vec::new();
    for (prefix, url, wanted) in known {
        // A property given by the user is kept, so its extension is declared.
        let mut used = options.properties.keys().any(|key| key.starts_with(prefix));
        let fields = bands.iter_mut().flatten().filter_map(Value::as_object_mut);
        for map in std::iter::once(&mut properties).chain(fields) {
            map.retain(|key, _| !key.starts_with(prefix) || wanted);
            used |= map.keys().any(|key| key.starts_with(prefix));
        }
        if used {
            extensions.push(url.to_string());
        }
    }
    for e in &options.extensions {
        if !extensions.contains(e) {
            extensions.push(e.clone());
        }
    }
    properties.extend(options.properties.clone());

    let mut asset = Map::new();
    asset.insert("href".into(), json!(href));
    if let Some(media_type) = options.asset_media_type.clone().or_else(|| media_type.map(str::to_string)) {
        asset.insert("type".into(), json!(media_type));
    }
    asset.insert("roles".into(), json!(options.asset_roles));
    if let Some(bands) = bands {
        asset.insert("bands".into(), json!(bands));
    }

    let footprint = grid.and_then(|(gt, size)| footprint(&gt, size, &crs, options));
    if footprint.is_none() {
        crate::warnings::warn(format!(
            "STAC: '{}' has no georeferencing that places it in longitude and latitude: its item has a null geometry",
            redact_diagnostic_location(location)
        ));
    }
    let mut item = Map::new();
    item.insert("type".into(), json!("Feature"));
    item.insert("stac_version".into(), json!(STAC_VERSION));
    item.insert("stac_extensions".into(), json!(extensions));
    item.insert("id".into(), json!(id));
    match footprint {
        Some((geometry, bbox)) => {
            item.insert("geometry".into(), geometry);
            item.insert("bbox".into(), json!(bbox));
        }
        // STAC has no `bbox` for an item without a geometry.
        None => {
            item.insert("geometry".into(), Value::Null);
        }
    }
    item.insert("properties".into(), Value::Object(properties));
    let mut links = Vec::new();
    if let Some(collection) = &options.collection {
        let href = options.collection_url.as_ref().unwrap_or(collection);
        links.push(json!({ "rel": "collection", "href": href, "type": "application/json" }));
    }
    item.insert("links".into(), json!(links));
    item.insert("assets".into(), json!({ options.asset_name.as_str(): asset }));
    if let Some(collection) = &options.collection {
        item.insert("collection".into(), json!(collection));
    }
    Ok(Value::Object(item))
}

/// The location an asset links: the `ept.json` of an `ept://` name, otherwise `location`.
pub(crate) fn asset_location(location: &str) -> String {
    match location.strip_prefix("ept://") {
        Some(dataset) if dataset.split(['?', '#']).next().is_some_and(|p| p.ends_with("ept.json")) => dataset.to_string(),
        Some(dataset) => format!("{}/ept.json", dataset.trim_end_matches('/')),
        None => location.to_string(),
    }
}

/// `location` as a link, in which a Windows path cannot have backslashes.
fn forward_slashes(location: String) -> String {
    if cfg!(windows) && !location.contains("://") && !location.starts_with(r"\\?\") { location.replace('\\', "/") } else { location }
}

/// Whether `location` is a URL of a web server or file, whose names are encoded and end at a `?` or `#`.
/// The names of local files and the keys of object stores are neither.
pub(crate) fn is_encoded(location: &str) -> bool {
    ["http://", "https://", "file://"].iter().any(|s| location.get(..s.len()).is_some_and(|l| l.eq_ignore_ascii_case(s)))
}

/// A location's file name without its last extension, or the folder's name of an EPT dataset.
pub(crate) fn file_stem(location: &str) -> String {
    let location = location.strip_prefix(r"\\?\").unwrap_or(location);
    let location = location.trim_start_matches("/vsicurl/");
    let path = if is_encoded(location) { location.split(['?', '#']).next().unwrap_or(location) } else { location };
    if let Some(folder) = path.strip_suffix("ept.json").and_then(|p| p.strip_suffix(['/', '\\'])).filter(|p| !p.is_empty()) {
        return folder.rsplit(['/', '\\']).next().unwrap_or(folder).to_string();
    }
    let name = path.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or(path);
    name.rsplit_once('.').map_or(name, |(stem, _)| stem).to_string()
}

/// The item's `datetime`, with `start_datetime` and `end_datetime` for an interval: as given, else
/// as `recorded` by the dataset, a `what` (its time, or first and last ones, in milliseconds since
/// the Unix epoch).
pub(crate) fn times(
    options: &StacItemOptions,
    what: &str,
    recorded: impl FnOnce() -> Option<(i64, Option<i64>)>,
) -> Result<Map<String, Value>> {
    let parse = |s: &str| {
        instant(s).ok_or_else(|| {
            Error::InvalidArgument(format!("'{s}' is not a date-time: give one such as 2024-06-01T10:30:00Z, a date, or START/END"))
        })
    };
    let given = options.datetime.as_deref();
    let (time, interval) = if options.start_datetime.is_some() || options.end_datetime.is_some() {
        let (Some(start), Some(end)) = (&options.start_datetime, &options.end_datetime) else {
            return Err(Error::InvalidArgument("give both the start and the end datetime, or neither".into()));
        };
        if given.is_some_and(|g| g.contains('/')) {
            return Err(Error::InvalidArgument(
                "give the interval once: as the datetime START/END, or as the start and end datetimes".into(),
            ));
        }
        (given.map(parse).transpose()?, Some((parse(start)?, parse(end)?)))
    } else if let Some(given) = given {
        match given.split_once('/') {
            Some((start, end)) => (None, Some((parse(start)?, parse(end)?))),
            None => (Some(parse(given)?), None),
        }
    } else {
        let (start, end) = recorded().ok_or_else(|| {
            Error::InvalidArgument(format!(
                "a STAC item needs the time of its data, which this {what} does not record: give a datetime, such as \
                 2024-06-01T10:30:00Z or START/END"
            ))
        })?;
        end.map_or((Some(start), None), |end| (None, Some((start, end))))
    };
    let mut out = Map::new();
    let text = |t| format_datetime(t, true);
    out.insert("datetime".into(), json!(time.map(text)));
    if let Some((start, end)) = interval {
        if end < start {
            let shown = match (&options.start_datetime, &options.end_datetime) {
                (Some(start), Some(end)) => format!("{start}/{end}"),
                _ => given.unwrap_or_default().to_string(),
            };
            return Err(Error::InvalidArgument(format!("the interval '{shown}' ends before it starts")));
        }
        out.insert("start_datetime".into(), json!(text(start)));
        out.insert("end_datetime".into(), json!(text(end)));
    }
    Ok(out)
}

/// Milliseconds since the Unix epoch of a date, an ISO 8601 date-time or a TIFF `DateTime`
/// (`YYYY:MM:DD HH:MM:SS`), taken as UTC without an offset. `None` for a time that does not exist.
pub(crate) fn instant(text: &str) -> Option<i64> {
    let mut text = text.trim().to_string();
    if text.is_ascii() && text.len() >= 10 && text.as_bytes()[4] == b':' && text.as_bytes()[7] == b':' {
        text.replace_range(4..5, "-");
        text.replace_range(7..8, "-");
    }
    let date = text.get(..10)?;
    if format_date(parse_date(date)?.into()) != date {
        return None;
    }
    let time = text.get(10..)?.as_bytes();
    if !time.is_empty() {
        let pair = |i: usize| -> Option<u8> { std::str::from_utf8(time.get(i..i + 2)?).ok()?.parse().ok() };
        if time.get(3) != Some(&b':') || time.get(6) != Some(&b':') || pair(1)? > 23 || pair(4)? > 59 || pair(7)? > 59 {
            return None;
        }
        if !is_offset(after_fraction(time.get(9..)?)?) {
            return None;
        }
    }
    parse_datetime(&text)
}

/// What follows the fraction of a second, if there is one. `None` for a fraction without digits.
fn after_fraction(time: &[u8]) -> Option<&[u8]> {
    let Some(fraction) = time.strip_prefix(b".") else { return Some(time) };
    let digits = fraction.iter().take_while(|b| b.is_ascii_digit()).count();
    (digits > 0).then(|| &fraction[digits..])
}

/// Whether `text` is a whole UTC offset: none, `Z`, `+hh:mm` or `+hhmm`.
fn is_offset(text: &[u8]) -> bool {
    let below = |tens: u8, ones: u8, limit: u8| tens.is_ascii_digit() && ones.is_ascii_digit() && (tens - b'0') * 10 + ones - b'0' < limit;
    match *text {
        [] | [b'Z'] => true,
        [b'+' | b'-', h, i, b':', m, n] | [b'+' | b'-', h, i, m, n] => below(h, i, 24) && below(m, n, 60),
        _ => false,
    }
}

/// The CRS in the projection extension's fields: `proj:code`, or `proj:projjson` for one without a
/// code.
pub(crate) fn crs_properties(properties: &mut Map<String, Value>, crs: &SpatialRef) {
    let code = if crs.is_unknown() { None } else { crate::info::CrsSummary::new(crs).code().or_else(|| crs.authority_code()) };
    properties.insert("proj:code".into(), json!(code));
    if code.is_none()
        && !crs.is_unknown()
        && let Some(projjson) = crs.to_projjson().ok().and_then(|s| serde_json::from_str::<Value>(&s).ok())
    {
        properties.insert("proj:projjson".into(), projjson);
    }
}

/// One entry of the asset's `bands`.
fn band(info: &RasterInfo, index: usize, pixels: u64, sampling: Option<&str>, color: &str) -> Value {
    let b = &info.bands[index];
    let mut out = Map::new();
    out.insert("name".into(), json!(format!("b{}", b.band)));
    if let Some(description) = b.description.as_ref().filter(|d| !d.is_empty()) {
        out.insert("description".into(), json!(description));
    }
    // GDAL's names are STAC's but for their case (`CFloat32`) and Byte.
    let data_type = if b.data_type == "Byte" { "uint8".to_string() } else { b.data_type.to_ascii_lowercase() };
    out.insert("data_type".into(), json!(data_type));
    if let Some(nodata) = b.nodata {
        let value = match nodata {
            v if v.is_nan() => json!("nan"),
            v if v.is_infinite() => json!(if v > 0.0 { "inf" } else { "-inf" }),
            v => json!(v),
        };
        out.insert("nodata".into(), value);
    }
    if let Some(unit) = &b.unit {
        out.insert("unit".into(), json!(unit));
    }
    if let Some(s) = &b.statistics {
        let members = [
            ("minimum", s.min),
            ("maximum", s.max),
            ("mean", s.mean),
            ("stddev", s.std_dev),
            ("valid_percent", s.valid_count as f64 / pixels as f64 * 100.0),
        ];
        // Infinite pixels give statistics JSON has no numbers for.
        let members: Map<String, Value> = members.into_iter().filter(|(_, v)| v.is_finite()).map(|(k, v)| (k.into(), json!(v))).collect();
        out.insert("statistics".into(), Value::Object(members));
    }
    for (key, value) in [("raster:scale", b.scale), ("raster:offset", b.offset)] {
        if let Some(value) = value.filter(|v| v.is_finite()) {
            out.insert(key.into(), json!(value));
        }
    }
    if let Some(sampling) = sampling.map(str::to_ascii_lowercase).filter(|s| matches!(s.as_str(), "area" | "point")) {
        out.insert("raster:sampling".into(), json!(sampling));
    }
    // The color interpretations that name one common band; `SWIR`, for one, could be two.
    let common = match color {
        "Pan" => "pan",
        "Coastal" => "coastal",
        "Blue" => "blue",
        "Green" => "green",
        "Yellow" => "yellow",
        "Red" => "red",
        "RedEdge" => "rededge",
        "NIR" => "nir",
        "LWIR" => "lwir",
        _ => "",
    };
    if !common.is_empty() {
        out.insert("eo:common_name".into(), json!(common));
    }
    Value::Object(out)
}

/// The media type of a raster format, for those with one.
fn media_type(driver: RasterDriver, georeferenced: bool) -> Option<&'static str> {
    Some(match driver {
        RasterDriver::Cog => "image/tiff; application=geotiff; profile=cloud-optimized",
        RasterDriver::GTiff if georeferenced => "image/tiff; application=geotiff",
        RasterDriver::GTiff => "image/tiff",
        RasterDriver::JP2 => "image/jp2",
        RasterDriver::PNG => "image/png",
        RasterDriver::JPEG => "image/jpeg",
        RasterDriver::WEBP => "image/webp",
        RasterDriver::GPKG => "application/geopackage+sqlite3",
        RasterDriver::Zarr => "application/vnd.zarr",
        RasterDriver::NetCDF => "application/netcdf",
        RasterDriver::HDF5 => "application/x-hdf5",
        RasterDriver::HDF4 => "application/x-hdf",
        RasterDriver::PMTiles => "application/vnd.pmtiles",
        _ => return None,
    })
}

/// A raster's outline in WGS 84 and its bounding box, or `None` when its CRS is unknown, not of
/// the Earth or does not reach some of the outline.
///
/// As GeoJSON (RFC 7946) asks, an outline that crosses the antimeridian is a MultiPolygon cut
/// there, with a bounding box whose west is greater than its east.
fn footprint(gt: &[f64; 6], [cols, rows]: [usize; 2], crs: &SpatialRef, options: &StacItemOptions) -> Option<(Value, [f64; 4])> {
    if crs.is_unknown() || !crs.is_earth() {
        return None;
    }
    let to_wgs84 = Transformer::new(crs, &SpatialRef::from_epsg(4326).ok()?).ok()?;
    // Straight in longitude and latitude already.
    let straight = crs.is_geographic() && !crs.is_rotated_pole();
    // The outline is followed in small steps, which tell a crossing of the antimeridian from a
    // long edge, and every `step`th point kept.
    let kept = if straight { 1 } else { options.densify.checked_add(1)? };
    let step = 32usize.div_ceil(kept);
    let edge = kept.checked_mul(step)?;
    let (w, h) = (cols as f64, rows as f64);
    let corners = [(0.0, 0.0), (0.0, h), (w, h), (w, 0.0), (0.0, 0.0)];
    let mut ring: Vec<(f64, f64)> = Vec::new();
    for side in corners.windows(2) {
        for i in 0..edge {
            let t = i as f64 / edge as f64;
            let (p, l) = (side[0].0 + (side[1].0 - side[0].0) * t, side[0].1 + (side[1].1 - side[0].1) * t);
            let (x, y) = (gt[0] + p * gt[1] + l * gt[2], gt[3] + p * gt[4] + l * gt[5]);
            let (lon, lat) = to_wgs84.transform(x, y).ok()?;
            if !lon.is_finite() || !lat.is_finite() {
                return None;
            }
            ring.push((lon, lat.clamp(-90.0, 90.0)));
        }
    }
    ring.push(ring[0]);
    let mut turns = 0.0;
    for i in 1..ring.len() {
        let jump = ring[i].0 + turns - ring[i - 1].0;
        turns -= 360.0 * (jump / 360.0).round();
        ring[i].0 += turns;
    }
    // An outline around a pole ends a turn away from its start: it is closed along the pole.
    let last = ring.len() - 1;
    let turned = ring[last].0 - ring[0].0;
    let mut ring: Vec<(f64, f64)> = ring.into_iter().step_by(step).collect();
    if turned.abs() > 180.0 {
        let mean = ring.iter().map(|p| p.1).sum::<f64>() / ring.len() as f64;
        let (start, end, pole) = (ring[0], ring[ring.len() - 1], if mean < 0.0 { -90.0 } else { 90.0 });
        ring.extend([(end.0, pole), (start.0, pole), start]);
    }
    let polygons = cut_at_antimeridian(ring);
    let polygons: Vec<Vec<(f64, f64)>> = polygons
        .into_iter()
        .map(|ring| {
            let mut ring: Vec<_> = ring.into_iter().map(|(x, y)| (round(x, options.precision), round(y, options.precision))).collect();
            // Rounding can turn a small outline over.
            if signed_area(&ring) < 0.0 {
                ring.reverse();
            }
            ring
        })
        .collect();
    let lats = || polygons.iter().flatten().map(|p| p.1);
    let (south, north) = (lats().fold(f64::INFINITY, f64::min), lats().fold(f64::NEG_INFINITY, f64::max));
    let west = |ring: &[(f64, f64)]| ring.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
    let east = |ring: &[(f64, f64)]| ring.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max);
    let coordinates = |ring: &[(f64, f64)]| json!([ring.iter().map(|p| json!([p.0, p.1])).collect::<Vec<_>>()]);
    match polygons.as_slice() {
        [one] => Some((json!({ "type": "Polygon", "coordinates": coordinates(one) }), [west(one), south, east(one), north])),
        [a, b] => {
            // Together they may go all the way around, as about a pole.
            let (w, e) = if west(a) <= east(b) { (-180.0, 180.0) } else { (west(a), east(b)) };
            Some((json!({ "type": "MultiPolygon", "coordinates": [coordinates(a), coordinates(b)] }), [w, south, e, north]))
        }
        _ => None,
    }
}

fn round(v: f64, precision: Option<u8>) -> f64 {
    match precision {
        Some(p) if p < 16 => {
            let scale = 10f64.powi(p.into());
            (v * scale).round() / scale
        }
        _ => v,
    }
}

/// A closed ring of continuous longitudes as one or two counterclockwise rings within
/// [-180, 180]: the part west of the antimeridian, then the part past it.
fn cut_at_antimeridian(mut ring: Vec<(f64, f64)>) -> Vec<Vec<(f64, f64)>> {
    let min = |r: &[(f64, f64)]| r.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
    let max = |r: &[(f64, f64)]| r.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max);
    if signed_area(&ring) < 0.0 {
        ring.reverse();
    }
    // A global grid of pixel centers reaches past both ends (-180.125 to 180.125).
    if max(&ring) - min(&ring) > 360.0 + LON_EPS {
        let lat = |f: fn(f64, f64) -> f64, start: f64| ring.iter().map(|p| p.1).fold(start, f);
        let (s, n) = (lat(f64::min, f64::INFINITY), lat(f64::max, f64::NEG_INFINITY));
        return vec![vec![(-180.0, s), (180.0, s), (180.0, n), (-180.0, n), (-180.0, s)]];
    }
    let turns = ((min(&ring) + 180.0 + LON_EPS) / 360.0).floor() * 360.0;
    for p in &mut ring {
        p.0 = (p.0 - turns).max(-180.0);
    }
    if max(&ring) <= 180.0 + LON_EPS {
        for p in &mut ring {
            p.0 = p.0.min(180.0);
        }
        return vec![ring];
    }
    let before = clip(&ring, |x| 180.0 - x);
    let past = clip(&ring, |x| x - 180.0).into_iter().map(|(x, y)| (x - 360.0, y)).collect();
    vec![before, past]
}

/// The part of a closed ring where `inside(longitude)`, a signed distance to 180 degrees, is not
/// negative (Sutherland-Hodgman against one meridian).
fn clip(ring: &[(f64, f64)], inside: impl Fn(f64) -> f64) -> Vec<(f64, f64)> {
    let mut out: Vec<(f64, f64)> = Vec::new();
    let mut push = |p: (f64, f64)| {
        if out.last() != Some(&p) {
            out.push(p);
        }
    };
    for side in ring.windows(2) {
        let (a, b) = (side[0], side[1]);
        let (da, db) = (inside(a.0), inside(b.0));
        if da >= 0.0 {
            push(a);
        }
        if (da > 0.0 && db < 0.0) || (da < 0.0 && db > 0.0) {
            push((180.0, a.1 + (b.1 - a.1) * da / (da - db)));
        }
    }
    if out.first() != out.last() {
        out.push(out[0]);
    }
    out
}

fn signed_area(ring: &[(f64, f64)]) -> f64 {
    ring.windows(2).map(|s| s[0].0 * s[1].1 - s[1].0 * s[0].1).sum()
}

#[cfg(test)]
mod tests {
    #[test]
    fn windows_paths_are_linked_with_forward_slashes() {
        let link = |location: &str| super::forward_slashes(location.into());
        assert_eq!(link(r"C:\a\b.tif"), if cfg!(windows) { "C:/a/b.tif" } else { r"C:\a\b.tif" });
        assert_eq!(link(r"https://example.com/a\b.tif"), r"https://example.com/a\b.tif");
    }

    #[cfg(windows)]
    #[test]
    fn links_to_another_drive_or_share_have_forward_slashes() {
        let link = |path: &str| super::forward_slashes(crate::relative_link::relative(path.as_ref(), r"\\?\D:\items".as_ref()));
        assert_eq!(link(r"\\?\C:\a\b.tif"), "C:/a/b.tif");
        assert_eq!(link(r"\\?\UNC\server\share\b.tif"), "//server/share/b.tif");
    }

    #[test]
    fn links_with_a_query_give_a_warning_without_it() {
        let warned = |location: &str, href: Option<&str>| {
            let described = super::Described {
                properties: Default::default(),
                bands: None,
                media_type: None,
                grid: Some(([0.0, 1.0, 0.0, 0.0, 0.0, -1.0], [1, 1])),
                crs: crate::crs::SpatialRef::from_epsg(4326).unwrap(),
            };
            let options = super::StacItemOptions { asset_href: href.map(Into::into), ..Default::default() };
            let (item, warnings) = crate::warnings::capture(|| super::assemble(described, location, &options).unwrap());
            assert_eq!(item["assets"]["data"]["href"], href.unwrap_or(location));
            warnings
        };
        let signed = "https://example.com/a.tif?sig=secret";
        let warnings = warned(signed, None);
        assert!(warnings.len() == 1 && warnings[0].contains("access token") && !warnings[0].contains("secret"), "{warnings:?}");
        assert!(warned(signed, Some("https://example.com/a.tif")).is_empty());
        assert!(warned("https://example.com/a.tif", None).is_empty());
    }

    #[test]
    fn times_have_whole_offsets() {
        for time in ["2024-06-01T10:30:00Z", "2024-06-01T12:30:00+02:00", "2024-06-01T08:00:00.000-0230", "2024:06:01 10:30:00"] {
            assert_eq!(super::instant(time), Some(1_717_237_800_000), "{time}");
        }
        for offset in ["+02:99", "+24:00", "+02:00junk", "+02", "+0:200", ".Z", "Zjunk", "junk"] {
            assert_eq!(super::instant(&format!("2024-06-01T10:30:00{offset}")), None, "{offset}");
        }
    }
}
