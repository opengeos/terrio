//! Virtual point clouds (VPC): a STAC ItemCollection with one item per tile, as PDAL's
//! `pdal_wrench build_vpc` writes it and PDAL's `readers.stac` and QGIS read it. See
//! <https://github.com/PDAL/wrench/blob/main/vpc-spec.md>.

use super::crs::LasCrs;
use super::values::ValueType;
use super::{PointCloudReader, names, open_points};
use crate::crs::{SpatialRef, Transformer};
use crate::vfs::Location;
use crate::{Error, Result};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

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
        return Err(Error::Unsupported(format!("'{output}': a VPC is written to a local file")));
    };
    if !output_path.extension().is_some_and(|e| e.eq_ignore_ascii_case("vpc")) {
        return Err(Error::InvalidArgument(format!("'{output}': the name of a VPC ends in .vpc")));
    }
    let output_path = normalized(&output_path)?;
    let folder = output_path.parent().unwrap_or(Path::new(""));
    let tiles = expand_folders(inputs)?;
    if tiles.is_empty() {
        return Err(Error::InvalidArgument("no point clouds to index".into()));
    }

    let mut first: Option<(LasCrs, SpatialRef, String)> = None;
    let mut to_wgs84 = None;
    let mut ids = HashSet::new();
    let mut features = Vec::with_capacity(tiles.len());
    for tile in &tiles {
        let reader = open_points(tile).map_err(|e| Error::InvalidData(format!("{tile}: {e}")))?;
        let format = reader.format_name();
        if !matches!(format, "LAS" | "LAZ" | "COPC" | "EPT") {
            return Err(Error::Unsupported(format!("{tile}: a VPC links LAS, LAZ, COPC and EPT, not {format}")));
        }
        let crs = tile_crs(&reader);
        if crs.horizontal.is_unknown() {
            return Err(Error::Crs(format!("{tile} has no CRS, which a VPC needs for its footprint")));
        }
        match &first {
            Some((c, _, name)) => {
                let same_vertical = c.vertical_epsg == crs.vertical_epsg && c.vertical_name == crs.vertical_name;
                if !c.horizontal.same_as(&crs.horizontal) || !same_vertical {
                    return Err(Error::Crs(format!("{tile} and {name} have different CRSs: the tiles of a VPC must share one")));
                }
            }
            None => {
                let full = crs.with_vertical(&crs.horizontal);
                to_wgs84 = Some(Transformer::new(&crs.horizontal, &SpatialRef::from_epsg(4326)?)?);
                first = Some((crs, full, tile.clone()));
            }
        }
        let (Some((_, full, _)), Some(transformer)) = (&first, &to_wgs84) else { continue };
        let wkt = full.to_wkt().ok_or_else(|| Error::Crs(format!("{tile}: its CRS has no WKT")))?;
        let href = href(tile, folder)?;
        features.push(item(&reader, unique_id(tile, &mut ids), href, wkt, transformer)?);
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
fn item(reader: &PointCloudReader, id: String, href: String, wkt: String, to_wgs84: &Transformer) -> Result<Value> {
    let h = reader.header();
    let format = reader.format_name();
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
        "properties": {
            "datetime": datetime(h.creation_year, h.creation_day),
            "pc:count": h.point_count,
            "pc:type": "lidar",
            "pc:encoding": "?",
            "pc:schemas": schemas(reader.dimensions(), format != "EPT"),
            "proj:wkt2": wkt,
            "proj:geometry": { "type": "Polygon", "coordinates": [ring] },
            "proj:bbox": [x0, y0, z0, x1, y1, z1],
        },
        "links": [],
        "assets": { "data": { "href": href, "roles": ["data"] } },
    }))
}

/// `pc:schemas`: the dimensions under PDAL's names, types and order.
fn schemas(dimensions: Vec<(String, ValueType)>, las: bool) -> Vec<Value> {
    let mut out: Vec<(String, &str, usize)> = dimensions
        .into_iter()
        .map(|(name, kind)| {
            // PDAL reads the scan angle of every point format as a float of degrees.
            if name == "scan_angle" || name == "scan_angle_rank" {
                return ("ScanAngleRank".to_string(), "floating", 4);
            }
            let pdal = match name.as_str() {
                "x" => "X".to_string(),
                "y" => "Y".to_string(),
                "z" => "Z".to_string(),
                "scanner_channel" => "ScanChannel".to_string(),
                _ => names::to_pdal(&name),
            };
            let (kind, size) = match kind {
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
            };
            (pdal, kind, size)
        })
        .collect();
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
                    return Err(Error::InvalidArgument(format!("the folder {input} holds no LAS or LAZ file")));
                }
                files.sort();
                out.extend(files);
            }
            _ => out.push(input.clone()),
        }
    }
    Ok(out)
}

/// The link to a tile from a VPC in `folder`.
fn href(tile: &str, folder: &Path) -> Result<String> {
    if tile.starts_with("ept://") {
        return Ok(tile.to_string());
    }
    match Location::parse(tile) {
        Location::Local(path) => Ok(relative(&normalized(&path)?, folder)),
        Location::Zip { .. } => Err(Error::Unsupported(format!("{tile}: a VPC cannot link a member of a zip archive"))),
        _ => Ok(tile.to_string()),
    }
}

/// `path` made absolute, without `.` and `..` components.
fn normalized(path: &Path) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for part in std::path::absolute(path)?.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            _ => out.push(part),
        }
    }
    Ok(out)
}

/// `path` relative to `folder`, with `/` separators; `path` itself when they share no root (as on
/// two Windows drives). Both are normalized.
fn relative(path: &Path, folder: &Path) -> String {
    let (to, from): (Vec<_>, Vec<_>) = (path.components().collect(), folder.components().collect());
    let shared = to.iter().zip(&from).take_while(|(a, b)| same_name(a, b)).count();
    if shared == 0 {
        return path.to_string_lossy().into_owned();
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
