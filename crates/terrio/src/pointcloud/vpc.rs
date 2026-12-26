// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//! Virtual point clouds (VPC): a STAC ItemCollection with one item per tile, as PDAL's
//! `pdal_wrench build_vpc` writes it and PDAL's `readers.stac` and QGIS read it. See
//! <https://github.com/PDAL/wrench/blob/main/vpc-spec.md>.

use super::crs::LasCrs;
use super::las::{Field, LasHeader};
use super::read::{FormatReader, apply_options, check_driver, made_up_header, stride_for};
use super::values::ValueType;
use super::{Dimension, PointCloudReader, PointFilter, PointReadOptions, names, open_points};
use crate::crs::{SpatialRef, Transformer};
use crate::vfs::Location;
use crate::vsi::redact_diagnostic_location;
use crate::{Error, Result};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Whether VPC tile `href`s are confined to the VPC's own directory tree (for restricted MCP calls).
static CONFINED_VPC_TILES: AtomicBool = AtomicBool::new(false);

/// Confines `.vpc` tile `href`s in this process to relative paths inside the VPC's own directory
/// tree, refusing absolute paths, cross-location URLs and escaping symlinks.
pub fn confine_vpc_tiles() {
    CONFINED_VPC_TILES.store(true, Ordering::Relaxed);
}

fn vpc_tiles_confined() -> bool {
    CONFINED_VPC_TILES.load(Ordering::Relaxed)
}

/// The order PDAL lists the LAS dimensions in.
const PDAL_ORDER: &[&str] = &[
    "X",
    "Y",
    "Z",
    "Intensity",
    "ReturnNumber",
    "NumberOfReturns",
    "ScanDirectionFlag",
    "EdgeOfFlightLine",
    "Classification",
    "Synthetic",
    "KeyPoint",
    "Withheld",
    "Overlap",
    "ScanAngleRank",
    "UserData",
    "PointSourceId",
    "GpsTime",
    "ScanChannel",
    "Red",
    "Green",
    "Blue",
    "Infrared",
];

/// Writes the VPC of `inputs` to `output`, a local `.vpc` file, and returns the number of tiles.
///
/// An input is a LAS, LAZ or COPC file, an EPT dataset, or a local folder, which stands for the
/// LAS and LAZ files in it (not those of its subfolders). Only headers are read, except that a
/// remote LAS or LAZ file that is not COPC is downloaded whole. Local tiles are linked relative
/// to the folder of `output`, remote ones by the location given.
///
/// Every tile must have a CRS, and all must have the same one.
pub fn build_vpc(inputs: &[String], output: &str) -> Result<usize> {
    let Location::Local(output_path) = Location::parse(output) else {
        let shown = redact_diagnostic_location(output);
        return Err(Error::Unsupported(format!("'{shown}': a VPC is written to a local file")));
    };
    if !output_path.extension().is_some_and(|e| e.eq_ignore_ascii_case("vpc")) {
        let shown = redact_diagnostic_location(output);
        return Err(Error::InvalidArgument(format!("'{shown}': the name of a VPC ends in .vpc")));
    }
    let output_path = resolve_output(&output_path)?;
    let folder = output_path.parent().unwrap_or(Path::new(""));
    let tiles = expand_folders(inputs)?;
    if tiles.is_empty() {
        return Err(Error::InvalidArgument("no point clouds to index".into()));
    }

    let mut first: Option<(LasCrs, String, Option<Value>, String)> = None;
    let mut to_wgs84 = None;
    let mut ids = HashSet::new();
    let mut features = Vec::with_capacity(tiles.len());
    for tile in &tiles {
        let shown = redact_diagnostic_location(tile);
        let (target, href, id_source) = resolve_tile(tile, folder, &shown)?;
        let reader =
            open_points(&target).map_err(|e| Error::InvalidData(format!("{shown}: {}", redact_diagnostic_location(&e.to_string()))))?;
        let format = reader.format_name();
        if !matches!(format, "LAS" | "LAZ" | "COPC" | "EPT") {
            return Err(Error::Unsupported(format!("{shown}: a VPC links LAS, LAZ, COPC and EPT, not {format}")));
        }
        let crs = tile_crs(&reader);
        if crs.horizontal.is_unknown() {
            return Err(Error::Crs(format!("{shown} has no CRS, which a VPC needs for its footprint")));
        }
        match &first {
            Some((c, _, _, name)) => {
                let same_vertical = c.vertical_epsg == crs.vertical_epsg && c.vertical_name == crs.vertical_name;
                if !c.horizontal.same_as(&crs.horizontal) || !same_vertical {
                    return Err(Error::Crs(format!("{shown} and {name} have different CRSs: the tiles of a VPC must share one")));
                }
            }
            None => {
                let full = crs.with_vertical(&crs.horizontal);
                let wkt = full.to_wkt().ok_or_else(|| Error::Crs(format!("{shown}: its CRS has no WKT")))?;
                let projjson = full.to_projjson().ok().and_then(|s| serde_json::from_str::<Value>(&s).ok());
                to_wgs84 = Some(Transformer::new(&crs.horizontal, &SpatialRef::from_epsg(4326)?)?);
                first = Some((crs, wkt, projjson, shown.into_owned()));
            }
        }
        let (Some((_, wkt, projjson, _)), Some(transformer)) = (&first, &to_wgs84) else { continue };
        features.push(item(&reader, unique_id(&id_source, &mut ids), href, wkt, projjson.as_ref(), transformer)?);
    }

    let count = features.len();
    let document = json!({ "type": "FeatureCollection", "features": features });
    std::fs::write(&output_path, serde_json::to_vec(&document).map_err(|e| Error::InvalidData(e.to_string()))?)?;
    Ok(count)
}

/// The horizontal and vertical CRS of an open point cloud.
fn tile_crs(reader: &PointCloudReader) -> LasCrs {
    let (vertical_epsg, vertical_name) = reader.vertical_crs();
    LasCrs { horizontal: reader.crs().clone(), vertical_epsg, vertical_name }
}

/// The STAC item of one tile.
fn item(reader: &PointCloudReader, id: String, href: String, wkt: &str, projjson: Option<&Value>, to_wgs84: &Transformer) -> Result<Value> {
    let h = reader.header();
    let ([x0, y0, z0], [x1, y1, z1]) = (h.min, h.max);
    // The corners and their heights as PDAL's box polygon has them.
    let ring = [[x0, y0, z0], [x0, y1, z0], [x1, y1, z1], [x1, y0, z1], [x0, y0, z0]];
    let mut wgs84 = Vec::with_capacity(ring.len());
    for [x, y, z] in ring {
        let (lon, lat) = to_wgs84.transform(x, y)?;
        wgs84.push([lon, lat, z]);
    }
    let low = |i: usize| wgs84.iter().map(|p| p[i]).fold(f64::INFINITY, f64::min);
    let high = |i: usize| wgs84.iter().map(|p| p[i]).fold(f64::NEG_INFINITY, f64::max);
    let bbox = [low(0), low(1), z0, high(0), high(1), z1];
    // `proj:wkt2` is kept for QGIS (`QgsVirtualPointCloudProvider`, which ignores `proj:projjson`)
    // and `pdal_wrench` (which reads `proj:wkt2` unconditionally and writes PDAL's `compoundwkt`
    // there); `terrio-crs` has no WKT2 writer yet. `proj:projjson` is emitted alongside it so
    // strict STAC consumers and PDAL `readers.stac` (which checks `proj:projjson` first) receive
    // a spec-compliant PROJJSON v0.7 representation including any vertical CRS.
    let mut properties = serde_json::Map::new();
    properties.insert("datetime".into(), json!(datetime(h.creation_year, h.creation_day)));
    properties.insert("pc:count".into(), json!(h.point_count));
    properties.insert("pc:type".into(), json!("lidar"));
    properties.insert("pc:encoding".into(), json!("?"));
    properties.insert("pc:schemas".into(), json!(schemas(reader)));
    properties.insert("proj:wkt2".into(), json!(wkt));
    if let Some(projjson) = projjson {
        properties.insert("proj:projjson".into(), projjson.clone());
    }
    properties.insert("proj:geometry".into(), json!({ "type": "Polygon", "coordinates": [ring] }));
    properties.insert("proj:bbox".into(), json!([x0, y0, z0, x1, y1, z1]));
    Ok(json!({
        "type": "Feature",
        "stac_version": "1.0.0",
        "stac_extensions": [
            "https://stac-extensions.github.io/pointcloud/v1.0.0/schema.json",
            "https://stac-extensions.github.io/projection/v1.1.0/schema.json",
        ],
        "id": id,
        "geometry": { "type": "Polygon", "coordinates": [wgs84] },
        "bbox": bbox,
        "properties": properties,
        "links": [],
        "assets": { "data": { "href": href, "roles": ["data"] } },
    }))
}

/// The STAC `pc:schemas` type name and byte size of a `ValueType`.
fn schema_type(kind: ValueType) -> (&'static str, usize) {
    match kind {
        ValueType::U8 => ("unsigned", 1),
        ValueType::U16 => ("unsigned", 2),
        ValueType::U32 => ("unsigned", 4),
        ValueType::U64 => ("unsigned", 8),
        ValueType::I8 => ("signed", 1),
        ValueType::I16 => ("signed", 2),
        ValueType::I32 => ("signed", 4),
        ValueType::I64 => ("signed", 8),
        ValueType::F32 => ("floating", 4),
        ValueType::F64 => ("floating", 8),
    }
}

/// `pc:schemas`: the dimensions under PDAL's names, types and order.
///
/// Recognized standard dimensions map to PDAL's names while custom extra dimensions keep their
/// original names. Extra dimensions with a non-unit scale or non-zero offset are advertised as
/// 8-byte `floating` (`Double`), matching PDAL 2.10.2 (`LasReader::addDimensions`).
fn schemas(reader: &PointCloudReader) -> Vec<Value> {
    let las = reader.format_name() != "EPT";
    let mut out: Vec<(String, &str, usize)> = if let Some(layout) = reader.layout() {
        layout
            .fields
            .iter()
            .map(|f| {
                // PDAL reads the scan angle of every point format as a float of degrees.
                if f.name == "scan_angle" || f.name == "scan_angle_rank" {
                    return ("ScanAngleRank".to_string(), "floating", 4);
                }
                if matches!(f.field, Field::Extra(_)) {
                    let pdal = names::pdal_standard_ignore_case(&f.name).map(str::to_string).unwrap_or_else(|| f.name.clone());
                    let nonstandard = f.scale.is_some_and(|s| s != 1.0) || f.offset.is_some_and(|o| o != 0.0);
                    let (kind, size) = if nonstandard { ("floating", 8) } else { schema_type(f.value_type) };
                    return (pdal, kind, size);
                }
                let pdal = names::standard_to_pdal(&f.name).map(str::to_string).unwrap_or_else(|| f.name.clone());
                let (kind, size) = schema_type(f.value_type);
                (pdal, kind, size)
            })
            .collect()
    } else {
        let ept = reader.ept_info();
        reader
            .dimensions()
            .into_iter()
            .map(|(name, kind)| {
                // PDAL reads the scan angle of every point format as a float of degrees.
                if name == "scan_angle" || name == "scan_angle_rank" {
                    return ("ScanAngleRank".to_string(), "floating", 4);
                }
                let ept_dim = ept.and_then(|info| info.schema.iter().find(|d| names::from_pdal(&d.name) == name));
                let pdal = names::standard_to_pdal(&name).map(str::to_string).or_else(|| ept_dim.map(|d| d.name.clone())).unwrap_or(name);
                let nonstandard = ept_dim.is_some_and(|d| d.scale.is_some_and(|s| s != 1.0) || d.offset.is_some_and(|o| o != 0.0));
                let (kind, size) = if nonstandard { ("floating", 8) } else { schema_type(kind) };
                (pdal, kind, size)
            })
            .collect()
    };
    // PDAL lists an overlap flag for every LAS point format, those without one included.
    if las && !out.iter().any(|(name, ..)| name == "Overlap") {
        out.push(("Overlap".to_string(), "unsigned", 1));
    }
    // A stable sort: extra dimensions stay in the file's order, after the standard ones.
    out.sort_by_key(|(name, ..)| PDAL_ORDER.iter().position(|p| p == name).unwrap_or(PDAL_ORDER.len()));
    out.into_iter().map(|(name, kind, size)| json!({ "name": name, "type": kind, "size": size })).collect()
}

/// The RFC 3339 date of a LAS header's creation year and day of year. STAC requires a date, so a
/// header without a year gives 1970, and one without a day gives January 1 (as wrench does).
fn datetime(year: u16, day: u16) -> String {
    let (year, day) = if year == 0 { (1970, 1) } else { (year, day.max(1)) };
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let months = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    if day > if leap { 366 } else { 365 } {
        return format!("{year:04}-01-01T00:00:00Z");
    }
    let (mut month, mut day) = (1, day);
    for length in months {
        if day <= length {
            break;
        }
        day -= length;
        month += 1;
    }
    format!("{year:04}-{month:02}-{day:02}T00:00:00Z")
}

/// The inputs with each local folder replaced by its LAS and LAZ files, in name order.
fn expand_folders(inputs: &[String]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for input in inputs {
        match Location::parse(input) {
            Location::Local(path) if path.is_dir() => {
                let mut files = Vec::new();
                for entry in std::fs::read_dir(&path)? {
                    let file = entry?.path();
                    let point_cloud = file.extension().is_some_and(|e| e.eq_ignore_ascii_case("las") || e.eq_ignore_ascii_case("laz"));
                    if point_cloud && file.is_file() {
                        files.push(file.to_string_lossy().into_owned());
                    }
                }
                if files.is_empty() {
                    let shown = redact_diagnostic_location(input);
                    return Err(Error::InvalidArgument(format!("the folder {shown} holds no LAS or LAZ file")));
                }
                files.sort();
                out.extend(files);
            }
            _ => out.push(input.clone()),
        }
    }
    Ok(out)
}

/// Resolves a tile for opening, linking (`href`), and deriving its item id.
///
/// Local tiles are canonicalized through the filesystem so symbolic links are resolved before any
/// `..` components, and the same resolved path is used for both reading and `href`.
fn resolve_tile(tile: &str, folder: &Path, shown: &str) -> Result<(String, String, String)> {
    if let Some(dataset) = tile.strip_prefix("ept://") {
        // A local dataset is linked by its `ept.json`, relative to the VPC as other local tiles are:
        // as given, a relative path would be read against the working directory.
        if let Location::Local(path) = Location::parse(dataset) {
            let path = if dataset.ends_with("ept.json") { path } else { path.join("ept.json") };
            let resolved = std::fs::canonicalize(&path).map_err(|e| Error::InvalidData(format!("{shown}: {e}")))?;
            return Ok((resolved.to_string_lossy().into_owned(), relative(&resolved, folder), tile.to_string()));
        }
        return Ok((tile.to_string(), tile.to_string(), tile.to_string()));
    }
    match Location::parse(tile) {
        Location::Local(path) => {
            let resolved = std::fs::canonicalize(&path).map_err(|e| Error::InvalidData(format!("{shown}: {e}")))?;
            let resolved_str = resolved.to_string_lossy().into_owned();
            let link = relative(&resolved, folder);
            Ok((resolved_str.clone(), link, resolved_str))
        }
        Location::Zip { .. } => Err(Error::Unsupported(format!("{shown}: a VPC cannot link a member of a zip archive"))),
        _ => Ok((tile.to_string(), tile.to_string(), tile.to_string())),
    }
}

/// Resolves an output `.vpc` path by resolving its parent directory through the filesystem before
/// appending the file name, so symbolic links are resolved before any `..` components.
fn resolve_output(path: &Path) -> Result<PathBuf> {
    let abs = std::path::absolute(path)?;
    let Some(file_name) = abs.file_name() else {
        return resolve_existing_prefix(&abs);
    };
    let parent = abs.parent().unwrap_or(Path::new("."));
    Ok(resolve_existing_prefix(parent)?.join(file_name))
}

/// Canonicalizes `path`, or its deepest existing ancestor when trailing normal components do not
/// exist yet. Never lexically collapses `..` across symbolic links or missing directories.
fn resolve_existing_prefix(path: &Path) -> Result<PathBuf> {
    if let Ok(real) = std::fs::canonicalize(path) {
        return Ok(real);
    }
    let mut cur = path;
    let mut tail = Vec::new();
    while let Some(name) = cur.file_name() {
        let Some(parent) = cur.parent() else { break };
        tail.push(name.to_os_string());
        cur = parent;
        if let Ok(mut real) = std::fs::canonicalize(cur) {
            for part in tail.into_iter().rev() {
                real.push(part);
            }
            return Ok(real);
        }
    }
    Ok(path.to_path_buf())
}

/// `path` relative to `folder`, with `/` separators; `path` itself when they share no root (as on
/// two Windows drives). Both are resolved.
fn relative(path: &Path, folder: &Path) -> String {
    let (to, from): (Vec<_>, Vec<_>) = (path.components().collect(), folder.components().collect());
    let shared = to.iter().zip(&from).take_while(|(a, b)| same_name(a, b)).count();
    if shared == 0 {
        let s = path.to_string_lossy();
        return s.strip_prefix(r"\\?\").unwrap_or(&s).to_string();
    }
    // QGIS resolves only the links that start with `./`, those that go up included.
    let mut parts = vec![".".to_string()];
    parts.extend(std::iter::repeat_n("..".to_string(), from.len() - shared));
    parts.extend(to[shared..].iter().map(|c| c.as_os_str().to_string_lossy().into_owned()));
    parts.join("/")
}

/// Whether two path components name the same file: ignoring case on Windows.
fn same_name(a: &Component, b: &Component) -> bool {
    if cfg!(windows) { a.as_os_str().eq_ignore_ascii_case(b.as_os_str()) } else { a == b }
}

/// The tile's file name without its last extension, numbered when another tile has it already.
fn unique_id(tile: &str, taken: &mut HashSet<String>) -> String {
    // Strip Windows verbatim path prefix (`\\?\`) before splitting URL query/fragment delimiters,
    // otherwise the `?` in `\\?\C:\...` truncates the path to `\\` and yields an empty id.
    let tile = tile.strip_prefix(r"\\?\").unwrap_or(tile);
    let name = tile.split(['?', '#']).next().unwrap_or(tile);
    let name = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    let mut id = stem.to_string();
    let mut n = 1;
    while !taken.insert(id.clone()) {
        n += 1;
        id = format!("{stem}-{n}");
    }
    id
}

/// A `.vpc` read as one point cloud: a STAC ItemCollection, one item per tile. The VPC's own
/// metadata (the tiles' counts, bounds and CRS) is read when it is opened; a tile is opened only
/// as its points are read, and only when its footprint meets the requested bounds, so a read of a
/// region of a VPC of remote tiles fetches only the tiles that overlap it. The tiles must share
/// one CRS (as `build_vpc` requires) and one set of dimensions.
pub(crate) struct VpcReader {
    header: LasHeader,
    crs: LasCrs,
    /// The dimensions: the first item's `pc:schemas` until the first tile is opened, then the
    /// first tile's own (the schemas PDAL writes approximate: a scan angle as 4-byte `floating`,
    /// a scaled extra dimension as 8-byte `floating`, an overlap flag for every LAS format).
    dims: Vec<(String, ValueType)>,
    /// Per-dimension `(scale, offset)` of the adopted first tile, to reject incompatible transforms.
    dim_transforms: Vec<(f64, f64)>,
    /// The tiles, in the order their points are read.
    tiles: Vec<Tile>,
    /// The VPC's own location, for confining tile reads when required.
    vpc_path: String,
    /// Remote-document provenance for tiles opened from a remote VPC.
    asset_policy: Option<crate::stac::AssetReadPolicy>,
    /// Whether tile `href`s are confined to the VPC's own directory tree.
    confined: bool,
    /// Whether the first tile's dimensions and vertical CRS have been adopted.
    adopted: bool,
    /// Where a chunked read is: the tile being read and the tiles left.
    cursor: Option<VpcCursor>,
}

/// The horizontal box and optional z range of a tile's points in the tiles' CRS.
struct TileBounds {
    xy: [f64; 4],
    z: Option<(f64, f64)>,
}

/// One tile of a VPC: where it is, and its footprint in the tiles' CRS.
struct Tile {
    href: String,
    bounds: TileBounds,
}

/// Where a chunked read of a VPC is.
struct VpcCursor {
    reader: PointCloudReader,
    /// The index of the next tile to open.
    next: usize,
    /// The options the tiles are read with, their own thinning off (`max_points: None`): the VPC
    /// thins the concatenated tiles with one stride.
    options: PointReadOptions,
    stride: u64,
    chunk: usize,
    /// The points of the tiles read so far, kept by the stride.
    done: u64,
}

impl VpcReader {
    /// Opens a `.vpc`: reads its items, their counts, bounds and CRS, and the first item's
    /// `pc:schemas`. No tile is opened.
    pub(crate) fn open(path: &str) -> Result<Self> {
        check_driver("VPC", path)?;
        let _inherited = crate::stac::AssetReadPolicy::enter_nested(path)?;
        let asset_policy = crate::stac::AssetReadPolicy::for_document(path)?;
        let confined = vpc_tiles_confined();
        let shown = redact_diagnostic_location(path);
        let vpc_location = Location::parse(path);
        if matches!(vpc_location, Location::Zip { .. } | Location::Subfile { .. }) {
            return Err(Error::Unsupported(format!("{shown}: reading a VPC from an archive or subfile is not supported")));
        }
        let local = {
            let _observe = asset_policy.as_ref().map(crate::stac::AssetReadPolicy::observe_transport);
            crate::vfs::resolve(path)?
        };
        let bytes = std::fs::read(local.path()).map_err(|e| Error::Io(std::io::Error::new(e.kind(), format!("'{shown}': {e}"))))?;
        let doc: Value = serde_json::from_slice(&bytes).map_err(|e| Error::InvalidData(format!("{shown}: not a VPC: {e}")))?;
        if doc["type"] != "FeatureCollection" {
            return Err(Error::InvalidData(format!("{shown}: not a VPC: a FeatureCollection is expected")));
        }
        let features = doc["features"].as_array().ok_or_else(|| Error::InvalidData(format!("{shown}: not a VPC: no features")))?;
        if features.is_empty() {
            return Err(Error::InvalidArgument(format!("{shown}: no point clouds to read")));
        }
        let properties = &features[0]["properties"];
        let crs = crs_of(properties, &shown)?;
        let dims = schemas_of(properties, &shown)?;
        let mut tiles = Vec::with_capacity(features.len());
        let mut count = 0u64;
        let mut xy = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
        let mut z_bounds: Option<(f64, f64)> = None;
        for (i, feature) in features.iter().enumerate() {
            let raw_href = feature["assets"]["data"]["href"]
                .as_str()
                .ok_or_else(|| Error::InvalidData(format!("{shown}: item {i} has no assets.data.href")))?;
            if confined && !is_confined_relative_href(raw_href) {
                return Err(Error::InvalidArgument(format!(
                    "{shown}: item {i} tile href must stay within the VPC directory in restricted mode"
                )));
            }
            let href = resolve_href(path, &vpc_location, raw_href);
            if super::read::format_of(&href) == "VPC" {
                return Err(Error::InvalidData(format!("{shown}: item {i} links another VPC, which is not supported")));
            }
            let tile_bounds = bbox_of(feature, &shown, i)?;
            let n = feature["properties"]["pc:count"]
                .as_u64()
                .ok_or_else(|| Error::InvalidData(format!("{shown}: item {i} has no pc:count")))?;
            count = count.checked_add(n).ok_or_else(|| Error::InvalidData(format!("{shown}: item {i} pc:count overflows")))?;
            xy = [xy[0].min(tile_bounds.xy[0]), xy[1].min(tile_bounds.xy[1]), xy[2].max(tile_bounds.xy[2]), xy[3].max(tile_bounds.xy[3])];
            if let Some((z0, z1)) = tile_bounds.z {
                z_bounds = Some(match z_bounds {
                    Some((lo, hi)) => (lo.min(z0), hi.max(z1)),
                    None => (z0, z1),
                });
            }
            tiles.push(Tile { href, bounds: tile_bounds });
        }
        // LasHeader requires finite min/max; when no item provides z bounds, default to 0.0..0.0
        // while keeping each tile's z range unknown (`None`) so z_range filters never skip them.
        let (z0, z1) = z_bounds.unwrap_or((0.0, 0.0));
        let bounds = [xy[0], xy[1], z0, xy[2], xy[3], z1];
        let header = made_up_header(&dims, count, Some(bounds), &crs, None);
        Ok(Self {
            header,
            crs: LasCrs { horizontal: crs, vertical_epsg: None, vertical_name: None },
            dims,
            dim_transforms: Vec::new(),
            tiles,
            vpc_path: path.to_string(),
            asset_policy,
            confined,
            adopted: false,
            cursor: None,
        })
    }

    /// Opens the tile `href`; the first tile opened sets the VPC's dimensions and vertical CRS,
    /// the later ones must share the same CRS, dimensions and extra-dimension transforms.
    fn open_tile(&mut self, href: &str) -> Result<PointCloudReader> {
        if self.confined || vpc_tiles_confined() {
            check_confined_tile(href, &self.vpc_path)?;
        }
        let _doc_scope = self.asset_policy.as_ref().map(crate::stac::AssetReadPolicy::enter).transpose()?;
        let asset_target = href.strip_prefix("ept://").unwrap_or(href);
        let _tile_scope = crate::stac::AssetReadPolicy::enter_nested(asset_target)?;
        let shown = redact_diagnostic_location(href);
        let reader = open_points(href).map_err(|e| match e {
            Error::Unsupported(_) | Error::InvalidArgument(_) | Error::Crs(_) | Error::Cancelled | Error::ResourceLimit(_) => e,
            other => Error::InvalidData(format!("{shown}: {}", redact_diagnostic_location(&other.to_string()))),
        })?;
        let crs = tile_crs(&reader);
        let dims = reader.dimensions();
        let transforms = dim_transforms(&reader);
        if self.adopted {
            if !crs.horizontal.same_as(&self.crs.horizontal) {
                return Err(Error::Crs(format!("{shown}: its CRS differs from the VPC's CRS, which a VPC's tiles must share")));
            }
            if crs.vertical_epsg != self.crs.vertical_epsg || crs.vertical_name != self.crs.vertical_name {
                return Err(Error::Crs(format!(
                    "{shown}: its vertical CRS differs from the VPC's first tile, which a VPC's tiles must share"
                )));
            }
            if dims != self.dims {
                return Err(Error::InvalidData(format!(
                    "{shown}: its dimensions differ from the VPC's first tile, which a VPC's tiles must share"
                )));
            }
            if transforms != self.dim_transforms {
                return Err(Error::InvalidData(format!(
                    "{shown}: its extra-dimension scale or offset differs from the VPC's first tile, which a VPC's tiles must share"
                )));
            }
        } else {
            // A VPC's `proj:projjson`/`proj:wkt2` may be compound (horizontal + vertical, as
            // `build_vpc` writes it) or horizontal-only; compare the tile's full CRS and its
            // horizontal part against it.
            let full = crs.with_vertical(&crs.horizontal);
            if !full.same_as(&self.crs.horizontal) && !crs.horizontal.same_as(&self.crs.horizontal) {
                return Err(Error::Crs(format!("{shown}: its CRS differs from the VPC's CRS, which a VPC's tiles must share")));
            }
            // The first tile's own dimensions, transforms and CRS (horizontal + vertical) are the VPC's.
            self.dims = dims;
            self.dim_transforms = transforms;
            self.crs = crs;
            self.header = made_up_header(&self.dims, self.header.point_count, Some(self.header_bounds()), &self.crs.horizontal, None);
            self.adopted = true;
        }
        Ok(reader)
    }

    /// The VPC's bounds, from its header.
    fn header_bounds(&self) -> [f64; 6] {
        [self.header.min[0], self.header.min[1], self.header.min[2], self.header.max[0], self.header.max[1], self.header.max[2]]
    }
}

impl FormatReader for VpcReader {
    fn header(&self) -> &LasHeader {
        &self.header
    }

    fn crs(&self) -> &LasCrs {
        &self.crs
    }

    fn dimensions(&self) -> Vec<(String, ValueType)> {
        self.dims.clone()
    }

    fn format_name(&self) -> &'static str {
        "VPC"
    }

    fn prepare_template(&mut self) -> Result<()> {
        if !self.adopted
            && let Some(first) = self.tiles.first()
        {
            let href = first.href.clone();
            let _ = self.open_tile(&href)?;
        }
        Ok(())
    }

    fn start(&mut self, options: &PointReadOptions, chunk: usize) -> Result<()> {
        let mut next = 0;
        while next < self.tiles.len() && !tile_meets(&self.tiles[next], &options.filter) {
            next += 1;
        }
        self.cursor = if next < self.tiles.len() {
            let mut tile_options = options.clone();
            tile_options.max_points = None;
            let href = self.tiles[next].href.clone();
            let mut reader = self.open_tile(&href)?;
            reader.start_chunks(&tile_options, chunk)?;
            Some(VpcCursor {
                reader,
                next: next + 1,
                options: tile_options,
                stride: stride_for(self.header.point_count, options.max_points),
                chunk,
                done: 0,
            })
        } else {
            None
        };
        Ok(())
    }

    fn next_chunk(&mut self) -> Result<Option<Vec<Dimension>>> {
        let Some(mut cursor) = self.cursor.take() else { return Ok(None) };
        loop {
            if let Some(cloud) = cursor.reader.next_chunk()? {
                let n = cloud.len() as u64;
                let out = apply_options(cloud.dimensions, &PointFilter::default(), cursor.stride, cursor.done);
                cursor.done += n;
                if out.first().is_some_and(|d| !d.values.is_empty()) {
                    self.cursor = Some(cursor);
                    return Ok(Some(out));
                }
                continue;
            }
            while cursor.next < self.tiles.len() && !tile_meets(&self.tiles[cursor.next], &cursor.options.filter) {
                cursor.next += 1;
            }
            if cursor.next >= self.tiles.len() {
                return Ok(None);
            }
            let href = self.tiles[cursor.next].href.clone();
            let mut reader = self.open_tile(&href)?;
            reader.start_chunks(&cursor.options, cursor.chunk)?;
            cursor.reader = reader;
            cursor.next += 1;
        }
    }
}

/// The VPC's horizontal CRS: the first item's `proj:projjson`, else its `proj:wkt2`.
fn crs_of(properties: &Value, shown: &str) -> Result<SpatialRef> {
    let projjson_text = match &properties["proj:projjson"] {
        Value::Object(_) => Some(properties["proj:projjson"].to_string()),
        Value::String(s) => Some(s.clone()),
        _ => None,
    };
    if let Some(projjson) = projjson_text
        && let Ok(crs) = SpatialRef::from_projjson(&projjson)
        && !crs.is_unknown()
    {
        return Ok(crs);
    }
    if let Some(wkt) = properties["proj:wkt2"].as_str() {
        let crs = SpatialRef::from_wkt(wkt);
        if !crs.is_unknown() {
            return Ok(crs);
        }
    }
    Err(Error::Crs(format!("{shown}: the VPC's CRS is not readable (proj:projjson or proj:wkt2)")))
}

/// The first item's `pc:schemas` under terrio's names and types. An unknown kind or size is
/// skipped: the first tile's own dimensions replace them when the points are read.
fn schemas_of(properties: &Value, shown: &str) -> Result<Vec<(String, ValueType)>> {
    let schemas = properties["pc:schemas"].as_array().ok_or_else(|| {
        Error::InvalidData(format!("{shown}: the first item has no pc:schemas, which a VPC needs to describe its points"))
    })?;
    let mut dims = Vec::with_capacity(schemas.len());
    for schema in schemas {
        let name = names::from_pdal(schema["name"].as_str().unwrap_or_default());
        let size = schema["size"].as_u64().unwrap_or(0) as usize;
        if let Some(t) = value_type_of(schema["type"].as_str().unwrap_or_default(), size) {
            dims.push((name, t));
        }
    }
    if dims.is_empty() {
        return Err(Error::InvalidData(format!("{shown}: the first item's pc:schemas hold no readable dimension")));
    }
    Ok(dims)
}

/// Per-dimension `(scale, offset)` of an open tile, normalized so unscaled dimensions use `(1.0, 0.0)`.
fn dim_transforms(reader: &PointCloudReader) -> Vec<(f64, f64)> {
    if let Some(layout) = reader.layout() {
        layout.fields.iter().map(|f| (f.scale.unwrap_or(1.0), f.offset.unwrap_or(0.0))).collect()
    } else {
        vec![(1.0, 0.0); reader.dimensions().len()]
    }
}

/// The 2D box and optional z range of a tile's points in the tiles' CRS: `proj:bbox` when
/// present (6 values for 3D, 4 values for 2D), else the box of its `proj:geometry` (`Polygon`
/// or `MultiPolygon`). If those are 2D, falls back to the item's 6-element STAC `bbox` z range
/// when present; otherwise z stays unknown (`None`) so `z_range` filters do not skip the tile.
fn bbox_of(feature: &Value, shown: &str, index: usize) -> Result<TileBounds> {
    let top_z = feature["bbox"].as_array().filter(|b| b.len() == 6).and_then(|b| Some((b[2].as_f64()?, b[5].as_f64()?)));
    if let Some(b) = feature["properties"]["proj:bbox"].as_array() {
        if b.len() == 6
            && let (Some(x0), Some(y0), Some(z0), Some(x1), Some(y1), Some(z1)) =
                (b[0].as_f64(), b[1].as_f64(), b[2].as_f64(), b[3].as_f64(), b[4].as_f64(), b[5].as_f64())
        {
            return Ok(TileBounds { xy: [x0, y0, x1, y1], z: Some((z0, z1)) });
        }
        if b.len() == 4
            && let (Some(x0), Some(y0), Some(x1), Some(y1)) = (b[0].as_f64(), b[1].as_f64(), b[2].as_f64(), b[3].as_f64())
        {
            return Ok(TileBounds { xy: [x0, y0, x1, y1], z: top_z });
        }
    }
    let geom = &feature["properties"]["proj:geometry"];
    if let Some(coords) = geom["coordinates"].as_array() {
        let mut xy = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
        let mut z_bounds: Option<(f64, f64)> = None;
        let mut visit_ring = |ring: &[Value]| {
            for p in ring {
                let (Some(x), Some(y)) = (p.get(0).and_then(Value::as_f64), p.get(1).and_then(Value::as_f64)) else { continue };
                xy = [xy[0].min(x), xy[1].min(y), xy[2].max(x), xy[3].max(y)];
                if let Some(z) = p.get(2).and_then(Value::as_f64) {
                    z_bounds = Some(match z_bounds {
                        Some((lo, hi)) => (lo.min(z), hi.max(z)),
                        None => (z, z),
                    });
                }
            }
        };
        if geom["type"].as_str() == Some("MultiPolygon") {
            for poly in coords.iter().filter_map(Value::as_array) {
                for ring in poly.iter().filter_map(Value::as_array) {
                    visit_ring(ring);
                }
            }
        } else {
            for ring in coords.iter().filter_map(Value::as_array) {
                visit_ring(ring);
            }
        }
        if xy[0].is_finite() {
            return Ok(TileBounds { xy, z: z_bounds.or(top_z) });
        }
    }
    Err(Error::InvalidData(format!("{shown}: item {index} has no proj:bbox nor proj:geometry")))
}

/// The `ValueType` a `pc:schemas` entry of this kind and byte size denotes.
fn value_type_of(kind: &str, size: usize) -> Option<ValueType> {
    match (kind, size) {
        ("unsigned", 1) => Some(ValueType::U8),
        ("unsigned", 2) => Some(ValueType::U16),
        ("unsigned", 4) => Some(ValueType::U32),
        ("unsigned", 8) => Some(ValueType::U64),
        ("signed", 1) => Some(ValueType::I8),
        ("signed", 2) => Some(ValueType::I16),
        ("signed", 4) => Some(ValueType::I32),
        ("signed", 8) => Some(ValueType::I64),
        ("floating", 4) => Some(ValueType::F32),
        ("floating", 8) => Some(ValueType::F64),
        _ => None,
    }
}

/// Whether a tile's box meets a filter's bounds and z range, in the tiles' CRS.
fn tile_meets(tile: &Tile, filter: &PointFilter) -> bool {
    if let Some([x0, y0, x1, y1]) = filter.bounds
        && (tile.bounds.xy[0] > x1 || tile.bounds.xy[2] < x0 || tile.bounds.xy[1] > y1 || tile.bounds.xy[3] < y0)
    {
        return false;
    }
    if let (Some((z0, z1)), Some((tz0, tz1))) = (filter.z_range, tile.bounds.z)
        && (tz0 > z1 || tz1 < z0)
    {
        return false;
    }
    true
}

/// Where a tile's `href` points: an `ept://` path, URL or object as it is; for local VPCs an
/// absolute path as it is and a relative path against the VPC's folder; for remote VPCs resolved
/// via RFC 3986 against the VPC's URL or object key (including root-relative `/...` paths).
fn resolve_href(vpc_path: &str, vpc: &Location, href: &str) -> String {
    if href.starts_with("ept://") || href.contains("://") || href.starts_with("/vsi") {
        return href.to_string();
    }
    match vpc {
        Location::Local(path) => {
            if Path::new(href).is_absolute() || !matches!(Location::parse(href), Location::Local(_)) {
                href.to_string()
            } else {
                path.parent().unwrap_or(Path::new("")).join(href).to_string_lossy().into_owned()
            }
        }
        Location::Url(_) | Location::S3 { .. } => crate::stac::resolve_href(vpc_path, href),
        _ => href.to_string(),
    }
}

/// Whether `raw_href` is a relative path that lexically stays within the VPC's directory tree
/// (no scheme, no `/vsi` prefix, no `ept://`, no absolute path, no `..` climbing above root).
fn is_confined_relative_href(raw_href: &str) -> bool {
    if raw_href.is_empty()
        || raw_href.starts_with("ept://")
        || raw_href.contains("://")
        || raw_href.starts_with("/vsi")
        || raw_href.starts_with('/')
        || raw_href.starts_with('\\')
        || Path::new(raw_href).is_absolute()
        || !matches!(Location::parse(raw_href), Location::Local(_))
    {
        return false;
    }
    let path_part = raw_href.split(['?', '#']).next().unwrap_or(raw_href);
    let mut depth: isize = 0;
    for seg in path_part.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            _ => depth += 1,
        }
    }
    depth > 0
}

/// Verifies that a resolved tile stays within the VPC's directory tree (blocking symlink escapes
/// for local VPCs and cross-location or parent escapes for remote VPCs).
fn check_confined_tile(href: &str, vpc_path: &str) -> Result<()> {
    let shown_vpc = redact_diagnostic_location(vpc_path);
    match (Location::parse(href), Location::parse(vpc_path)) {
        (Location::Local(tile), Location::Local(vpc)) => {
            let parent = vpc.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
            let dir = std::fs::canonicalize(parent)?;
            let target = std::fs::canonicalize(&tile).map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    Error::InvalidArgument(format!("{shown_vpc}: VPC tile does not exist"))
                } else {
                    e.into()
                }
            })?;
            if !target.starts_with(&dir) {
                return Err(Error::InvalidArgument(format!(
                    "{shown_vpc}: VPC tile resolves outside the VPC directory, which is not allowed in restricted mode"
                )));
            }
            Ok(())
        }
        _ => {
            if !crate::vsi::dataset::in_source_tree(href, vpc_path)? {
                return Err(Error::InvalidArgument(format!(
                    "{shown_vpc}: VPC tile is outside the VPC directory, which is not allowed in restricted mode"
                )));
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_id_strips_windows_verbatim_prefix() {
        let mut taken = HashSet::new();
        assert_eq!(unique_id(r"\\?\C:\Users\runner\tiles\a.laz", &mut taken), "a");
        assert_eq!(unique_id(r"\\?\UNC\server\share\tiles\a.las", &mut taken), "a-2");
        assert_eq!(unique_id("https://example.com/tiles/b.copc.laz?sig=secret#frag", &mut taken), "b.copc");
    }

    #[test]
    fn resolve_href_preserves_url_authority_and_query() {
        let base = "https://example.com/a/b/index.vpc";
        let loc = Location::parse(base);
        assert_eq!(resolve_href(base, &loc, "./tile.laz"), "https://example.com/a/b/tile.laz");
        assert_eq!(resolve_href(base, &loc, "/tiles/tile.laz"), "https://example.com/tiles/tile.laz");
        assert_eq!(resolve_href(base, &loc, "../../../../tile.laz"), "https://example.com/tile.laz");
        assert_eq!(resolve_href(base, &loc, "tile.laz?k=a/b"), "https://example.com/a/b/tile.laz?k=a/b");
        let s3 = "s3://bucket/dir/index.vpc";
        let s3_loc = Location::parse(s3);
        assert_eq!(resolve_href(s3, &s3_loc, "./tile.laz"), "s3://bucket/dir/tile.laz");
        assert_eq!(resolve_href(s3, &s3_loc, "../../../tile.laz"), "s3://bucket/tile.laz");
    }

    #[test]
    fn bbox_of_supports_multipolygon_and_top_level_bbox_z() {
        let mp = json!({
            "bbox": [-81.0, 36.0, 10.0, -80.0, 37.0, 25.0],
            "properties": {
                "proj:geometry": {
                    "type": "MultiPolygon",
                    "coordinates": [
                        [[[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 0.0]]],
                        [[[20.0, 30.0], [40.0, 30.0], [40.0, 50.0], [20.0, 30.0]]]
                    ]
                }
            }
        });
        let b = bbox_of(&mp, "test.vpc", 0).unwrap();
        assert_eq!(b.xy, [0.0, 0.0, 40.0, 50.0]);
        assert_eq!(b.z, Some((10.0, 25.0)));
    }

    #[test]
    fn confined_relative_href_rejects_escapes_and_cross_locations() {
        assert!(is_confined_relative_href("./a.laz"));
        assert!(is_confined_relative_href("sub/a.laz"));
        assert!(is_confined_relative_href("./sub/../a.laz"));
        assert!(!is_confined_relative_href("../a.laz"));
        assert!(!is_confined_relative_href("/etc/passwd"));
        assert!(!is_confined_relative_href("https://example.com/a.laz"));
        assert!(!is_confined_relative_href("s3://bucket/a.laz"));
        assert!(!is_confined_relative_href("ept:///tmp/ept.json"));
        assert!(!is_confined_relative_href("/vsicurl/https://example.com/a.laz"));
    }

    #[test]
    fn crs_of_reads_projjson_object() {
        let projjson: Value = serde_json::from_str(&SpatialRef::from_epsg(32617).unwrap().to_projjson().unwrap()).unwrap();
        let props = json!({ "proj:projjson": projjson });
        let crs = crs_of(&props, "test.vpc").unwrap();
        assert_eq!(crs.epsg, Some(32617));
    }
}
