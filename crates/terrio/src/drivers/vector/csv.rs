// Written to match the behavior of:
//   GDAL v3.13.3:
//     ogr/ogrsf_frmts/csv/ogrcsvlayer.cpp
// No code is translated from these sources.

//! Comma-separated values with point geometries in X/Y columns or any geometry in a WKT column.
//!
//! Reading behaves like GDAL's CSV driver opened with `AUTODETECT_TYPE=YES` and the
//! `X_POSSIBLE_NAMES` / `Y_POSSIBLE_NAMES` / `GEOM_POSSIBLE_NAMES` open options set to common
//! names. Writing follows GDAL's `GEOMETRY=AS_WKT` (the default) or `GEOMETRY=AS_XY`.
//! `GEOMETRY=AS_EWKT`, a terrio extension that GDAL's CSV driver does not have, writes the WKT
//! column as PostGIS EWKT (`SRID=2180;POLYGON ((...))`) with the EPSG code of the layer CRS, and
//! reading a WKT column whose geometries all carry one `SRID=n;` prefix gives the layer EPSG:n.
//! Repeated headers are given distinct case-sensitive names with `_2`, `_3`, ... suffixes.
//! On collision, generated geometry columns use reserved `__terrio_*` headers, recognized only
//! as a leading geometry block under default inference. Ordinary suffixed attributes keep their
//! existing meaning. This naming policy is Terrio's.

use super::unique_column_names;
use crate::crs::SpatialRef;
use crate::vector::{Coord, Feature, FieldDef, FieldType, FieldValue, Geometry, GeometryType, Layer};
use crate::{Error, Result};
use std::collections::HashSet;

/// How [`CsvOptions`] writes geometries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CsvGeometry {
    /// A first `WKT` column with each geometry as well-known text (GDAL's `GEOMETRY=AS_WKT`).
    #[default]
    AsWkt,
    /// `X`, `Y` (and `Z`) first columns, for point layers (GDAL's `GEOMETRY=AS_XY`).
    AsXy,
    /// A first `WKT` column with each geometry as PostGIS extended WKT, `SRID=<EPSG code>;` and
    /// the WKT, so that the CRS survives a PostgreSQL `COPY` into a geometry column. The layer
    /// CRS must have an EPSG code. A terrio extension: GDAL's CSV driver has no
    /// `GEOMETRY=AS_EWKT` (its layer creation option list in GDAL 3.13.0's `ogrcsvdriver.cpp`
    /// offers `AS_WKT`, `AS_XYZ`, `AS_XY` and `AS_YX`).
    AsEwkt,
    /// No geometry columns.
    None,
}

/// Options for reading and writing CSV.
#[derive(Debug, Clone)]
pub struct CsvOptions {
    /// Column names that may hold X (longitude) coordinates, case-insensitive; a trailing `*`
    /// matches any suffix. Empty means the defaults: `x`, `lon`, `lng`, `long`, `longitude`,
    /// `easting`, `xcoord`, `x_coord`, `point_x`.
    pub x_possible_names: Vec<String>,
    /// Column names that may hold Y (latitude) coordinates. Empty means the defaults: `y`, `lat`,
    /// `latitude`, `northing`, `ycoord`, `y_coord`, `point_y`.
    pub y_possible_names: Vec<String>,
    /// Column names that may hold Z coordinates. Empty means the default, `z`.
    pub z_possible_names: Vec<String>,
    /// Column names that may hold WKT geometries. Empty means the defaults: `wkt`, `geometry`,
    /// `geom`, `the_geom`. Explicit matching names take precedence over X/Y inference.
    pub geom_possible_names: Vec<String>,
    /// Infer integer, real, date and date-time fields from the values (otherwise every field is a
    /// string, as GDAL does by default).
    pub autodetect_type: bool,
    /// Keep the columns geometries were read from as attribute fields (GDAL's default).
    pub keep_geom_columns: bool,
    /// The field separator. By default, detected from the header line (`,`, `;`, tab or `|`).
    pub separator: Option<u8>,
    /// The CRS of the coordinates. By default, EPSG:4326 when every coordinate is a valid
    /// longitude/latitude, and unknown otherwise.
    pub crs: Option<SpatialRef>,
    /// How to write geometries.
    pub geometry: CsvGeometry,
}

impl Default for CsvOptions {
    fn default() -> Self {
        Self {
            x_possible_names: Vec::new(),
            y_possible_names: Vec::new(),
            z_possible_names: Vec::new(),
            geom_possible_names: Vec::new(),
            autodetect_type: true,
            keep_geom_columns: true,
            separator: None,
            crs: None,
            geometry: CsvGeometry::AsWkt,
        }
    }
}

impl CsvOptions {
    /// Whether any CSV open option differs from its default.
    pub(crate) fn has_open_options(&self) -> bool {
        !self.x_possible_names.is_empty()
            || !self.y_possible_names.is_empty()
            || !self.z_possible_names.is_empty()
            || !self.geom_possible_names.is_empty()
            || !self.autodetect_type
            || !self.keep_geom_columns
            || self.separator.is_some()
            || self.crs.is_some()
    }

    /// Whether any CSV creation option differs from its default.
    pub(crate) fn has_creation_options(&self) -> bool {
        self.separator.is_some() || self.geometry != CsvGeometry::AsWkt
    }

    /// Sets an option by its GDAL name: the open options `X_POSSIBLE_NAMES`, `Y_POSSIBLE_NAMES`,
    /// `Z_POSSIBLE_NAMES`, `GEOM_POSSIBLE_NAMES` (comma-separated), `AUTODETECT_TYPE`,
    /// `KEEP_GEOM_COLUMNS` (YES/NO) and `SEPARATOR` (COMMA, SEMICOLON, TAB, PIPE or a character),
    /// and the creation option `GEOMETRY` (AS_WKT, AS_XY, NONE, and terrio's AS_EWKT). Returns
    /// `false` for other names.
    pub fn set(&mut self, key: &str, value: &str) -> Result<bool> {
        let list = || value.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect::<Vec<_>>();
        let yes = || crate::config::is_yes(value);
        match key.to_ascii_uppercase().as_str() {
            "X_POSSIBLE_NAMES" => self.x_possible_names = list(),
            "Y_POSSIBLE_NAMES" => self.y_possible_names = list(),
            "Z_POSSIBLE_NAMES" => self.z_possible_names = list(),
            "GEOM_POSSIBLE_NAMES" => self.geom_possible_names = list(),
            "AUTODETECT_TYPE" => self.autodetect_type = yes(),
            "KEEP_GEOM_COLUMNS" => self.keep_geom_columns = yes(),
            "SEPARATOR" => {
                self.separator = Some(match value.to_ascii_uppercase().as_str() {
                    "COMMA" => b',',
                    "SEMICOLON" => b';',
                    "TAB" => b'\t',
                    "PIPE" => b'|',
                    "SPACE" => b' ',
                    v if v.len() == 1 => v.as_bytes()[0],
                    _ => return Err(Error::InvalidArgument(format!("unknown CSV separator '{value}'"))),
                })
            }
            "GEOMETRY" => {
                self.geometry = match value.to_ascii_uppercase().as_str() {
                    "AS_WKT" => CsvGeometry::AsWkt,
                    "AS_XY" => CsvGeometry::AsXy,
                    "AS_EWKT" => CsvGeometry::AsEwkt,
                    "NONE" => CsvGeometry::None,
                    _ => return Err(Error::InvalidArgument(format!("unknown CSV GEOMETRY '{value}' (AS_WKT, AS_XY, AS_EWKT, NONE)"))),
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Sets a layer creation option by its GDAL name: `GEOMETRY` and `SEPARATOR`, which the
    /// writer uses. Returns `false` for other names, the open-only options of
    /// [`set`](Self::set) among them.
    ///
    /// ```
    /// let mut options = terrio::CsvOptions::default();
    /// assert!(options.set_creation("SEPARATOR", "SEMICOLON")?);
    /// assert!(!options.set_creation("X_POSSIBLE_NAMES", "lon")?);
    /// # Ok::<(), terrio::Error>(())
    /// ```
    pub fn set_creation(&mut self, key: &str, value: &str) -> Result<bool> {
        if !matches!(key.to_ascii_uppercase().as_str(), "GEOMETRY" | "SEPARATOR") {
            return Ok(false);
        }
        self.set(key, value)
    }
}

const X_NAMES: &[&str] = &["x", "lon", "lng", "long", "longitude", "easting", "xcoord", "x_coord", "point_x"];
const Y_NAMES: &[&str] = &["y", "lat", "latitude", "northing", "ycoord", "y_coord", "point_y"];
const Z_NAMES: &[&str] = &["z"];
const GEOM_NAMES: &[&str] = &["wkt", "geometry", "geom", "the_geom"];

pub(super) fn matches_name(column: &str, patterns: &[String], defaults: &[&str]) -> bool {
    let column = column.trim().to_ascii_lowercase();
    let check = |p: &str| {
        let p = p.to_ascii_lowercase();
        match p.strip_suffix('*') {
            Some(prefix) => column.starts_with(prefix),
            None => column == p,
        }
    };
    if patterns.is_empty() { defaults.iter().any(|p| check(p)) } else { patterns.iter().any(|p| check(p)) }
}

/// A free column name, retaining the base unless it collides with an existing name.
fn available_column_name(base: &str, occupied: impl Fn(&str) -> bool) -> String {
    if !occupied(base) {
        return base.to_string();
    }
    for suffix in 2usize.. {
        let candidate = format!("{base}_{suffix}");
        if !occupied(&candidate) {
            return candidate;
        }
    }
    unreachable!("a CSV cannot hold every possible column name")
}

/// A writer-owned marker, optionally followed by a canonical collision suffix.
fn geometry_marker(name: &str, base: &str) -> bool {
    name == base
        || name
            .strip_prefix(base)
            .and_then(|s| s.strip_prefix('_'))
            .is_some_and(|s| s.parse::<usize>().is_ok_and(|n| n >= 2 && n.to_string() == s))
}

/// The dimensionality of a complete, leading coordinate marker block.
fn marked_coordinates(header: &[String]) -> Option<bool> {
    let stem = header.first()?.strip_suffix("_x")?;
    let has_z = if geometry_marker(stem, "__terrio_xy2") {
        false
    } else if geometry_marker(stem, "__terrio_xy3") {
        true
    } else {
        return None;
    };
    if header.get(1)? != &format!("{stem}_y") || (has_z && header.get(2)? != &format!("{stem}_z")) {
        return None;
    }
    Some(has_z)
}

/// Reads a CSV file.
pub fn read(path: &str, options: &CsvOptions) -> Result<Layer> {
    let mut stream = CsvStream::open(path, options)?;
    let mut layer = stream.layer.clone();
    while let Some(rows) = stream.next_rows(65536)? {
        layer.features.extend(rows);
    }
    Ok(layer)
}

/// The CSV options for a file: a `.tsv` file is tab-separated unless a separator is given.
pub(crate) fn file_options(path: &str, options: &CsvOptions) -> CsvOptions {
    let tsv = crate::formats::extension(path).as_deref() == Some("tsv");
    CsvOptions { separator: options.separator.or(tsv.then_some(b'\t')), ..options.clone() }
}

/// Parses CSV text into a layer.
pub fn parse(text: &str, name: &str, options: &CsvOptions) -> Result<Layer> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let sep = options.separator.unwrap_or_else(|| detect_separator(text.lines().next().unwrap_or_default()));
    let mut scan = CsvScan::default();
    let mut rows = Records::new(text.as_bytes(), sep);
    let header = rows.next_record()?.ok_or_else(|| Error::InvalidData("CSV: empty file".into()))?;
    let header: Vec<String> = header.iter().map(|f| String::from_utf8_lossy(f).into_owned()).collect();
    scan.start(&header, options);
    while let Some(r) = rows.next_record()? {
        scan.add(&r);
    }
    let decoder = scan.finish(header, name, options, true);
    let mut layer = decoder.layer.clone();
    let mut rows = Records::new(text.as_bytes(), sep);
    rows.next_record()?;
    let mut fid = 1;
    while let Some(r) = rows.next_record()? {
        if let Some(f) = decoder.feature(fid, &r) {
            layer.push(f);
            fid += 1;
        }
    }
    Ok(layer)
}

/// The records the first pass hands to the threads at a time, or as many as hold this many bytes
/// (rows with large geometries), whichever comes first.
const SCAN_BATCH: usize = 16384;
const SCAN_BATCH_BYTES: usize = 64 << 20;

/// The rows of a CSV file, read as a stream: a first pass infers the field types, geometry
/// columns and CRS (as [`parse`] does over the whole text; the threads each scan a share of the
/// records read, and the shares are merged in order), the second decodes the rows.
pub(crate) struct CsvStream {
    /// The layer, without its features.
    pub layer: Layer,
    decoder: RowDecoder,
    rows: Records<std::io::BufReader<std::fs::File>>,
    fid: u64,
}

impl CsvStream {
    /// Whether any row has a geometry, or the file has coordinate columns: a CSV without either has
    /// no geometry field.
    pub(crate) fn has_geometry_field(&self) -> bool {
        self.decoder.has_geometry || self.layer.geom_type.is_some()
    }

    /// Opens a CSV file, scanning it once.
    pub(crate) fn open(path: &str, options: &CsvOptions) -> Result<Self> {
        let options = file_options(path, options);
        let name = std::path::Path::new(path).file_stem().and_then(|s| s.to_str()).unwrap_or("layer");
        let open = || -> Result<std::io::BufReader<std::fs::File>> {
            let mut r = std::io::BufReader::with_capacity(1 << 20, std::fs::File::open(path)?);
            // A UTF-8 byte order mark.
            if std::io::BufRead::fill_buf(&mut r)?.starts_with(b"\xEF\xBB\xBF") {
                std::io::BufRead::consume(&mut r, 3);
            }
            Ok(r)
        };
        let sep = match options.separator {
            Some(s) => s,
            None => {
                let mut line = Vec::new();
                std::io::BufRead::read_until(&mut open()?, b'\n', &mut line)?;
                detect_separator(&super::xml::decode(&line))
            }
        };
        let mut rows = Records::new(open()?, sep);
        let header = rows.next_record()?.ok_or_else(|| Error::InvalidData("CSV: empty file".into()))?;
        let mut scan = CsvScan::default();
        let mut utf8 = std::str::from_utf8(&header.concat()).is_ok();
        let header_bytes = header;
        // Decoded once the encoding is known.
        scan.start(&header_bytes.iter().map(|f| String::from_utf8_lossy(f).into_owned()).collect::<Vec<_>>(), &options);
        let mut batch = Vec::with_capacity(SCAN_BATCH);
        let mut batch_bytes = 0;
        loop {
            let next = rows.next_record()?;
            let done = next.is_none();
            batch_bytes += next.iter().flatten().map(Vec::len).sum::<usize>();
            batch.extend(next);
            if batch.len() == SCAN_BATCH || batch_bytes >= SCAN_BATCH_BYTES || done {
                utf8 &= scan.add_batch(&batch);
                batch.clear();
                batch_bytes = 0;
            }
            if done {
                break;
            }
        }
        let header: Vec<String> = header_bytes.iter().map(|f| decode_field(f, utf8)).collect();
        let decoder = scan.finish(header, name, &options, utf8);
        let mut layer = decoder.layer.clone();
        // As GDAL's CSV driver, the CRS of a `.prj` file next to it (which GDAL writes with
        // CREATE_CSVT=YES), for a layer with geometries. EWKT SRIDs take precedence: they are
        // stored with the rows themselves, and different ones leave the CRS unset.
        if options.crs.is_none() && decoder.has_geometry && !decoder.srids_decide_crs {
            let prj = std::path::Path::new(path).with_extension("prj");
            if let Some(crs) = std::fs::read(&prj).ok().and_then(|b| SpatialRef::parse_literal(String::from_utf8_lossy(&b).trim()).ok()) {
                crs.apply_to_layer(&mut layer);
            }
        }
        let mut rows = Records::new(open()?, sep);
        rows.next_record()?;
        Ok(Self { layer, decoder, rows, fid: 1 })
    }

    /// The features of the next `max` rows at most; `None` at the end.
    pub(crate) fn next_rows(&mut self, max: usize) -> Result<Option<Vec<Feature>>> {
        let mut records = Vec::with_capacity(max.min(65536));
        while records.len() < max.max(1) {
            match self.rows.next_record()? {
                Some(r) if !(r.len() == 1 && r[0].is_empty()) => records.push(r),
                Some(_) => {}
                None => break,
            }
        }
        if records.is_empty() {
            return Ok(None);
        }
        let first = self.fid;
        let decoder = &self.decoder;
        let features = crate::par::map_range(records.len(), |i| decoder.feature(first + i as u64, &records[i]));
        self.fid += records.len() as u64;
        Ok(Some(features.into_iter().flatten().collect()))
    }
}

/// A field's bytes as text: UTF-8, or Latin-1 for files that are not UTF-8.
fn decode_field(b: &[u8], utf8: bool) -> String {
    if utf8 { String::from_utf8_lossy(b).into_owned() } else { b.iter().map(|&c| c as char).collect() }
}

/// The type GDAL's `AUTODETECT_TYPE` infers from a column's values, inferred value by value.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct TypeInference {
    t: Option<FieldType>,
    text: bool,
}

impl TypeInference {
    /// Adds a value.
    pub(crate) fn add(&mut self, v: &str) {
        let v = v.trim();
        if self.text || v.is_empty() {
            return;
        }
        let vt = if is_integer(v) {
            FieldType::Integer
        } else if is_real(v) {
            FieldType::Float
        } else if is_datetime(v) {
            FieldType::DateTime
        } else if is_date(v) {
            FieldType::Date
        } else {
            self.text = true;
            return;
        };
        self.t = Some(match (self.t, vt) {
            (None, vt) => vt,
            (Some(a), b) if a == b => a,
            (Some(FieldType::Integer), FieldType::Float) | (Some(FieldType::Float), FieldType::Integer) => FieldType::Float,
            (Some(FieldType::Date), FieldType::DateTime) | (Some(FieldType::DateTime), FieldType::Date) => FieldType::DateTime,
            _ => {
                self.text = true;
                return;
            }
        });
    }

    /// Adds the values another `TypeInference` saw: the join of the two, as if its values had been
    /// added to this one.
    fn merge(&mut self, other: &Self) {
        if other.text {
            self.text = true;
        }
        if self.text {
            return;
        }
        self.t = match (self.t, other.t) {
            (None, t) | (t, None) => t,
            (Some(a), Some(b)) if a == b => Some(a),
            (Some(FieldType::Integer), Some(FieldType::Float)) | (Some(FieldType::Float), Some(FieldType::Integer)) => {
                Some(FieldType::Float)
            }
            (Some(FieldType::Date), Some(FieldType::DateTime)) | (Some(FieldType::DateTime), Some(FieldType::Date)) => {
                Some(FieldType::DateTime)
            }
            _ => {
                self.text = true;
                return;
            }
        };
    }

    /// Makes the column text, whatever its other values are.
    pub(crate) fn set_text(&mut self) {
        self.text = true;
    }

    /// The type inferred.
    pub(crate) fn field_type(&self) -> FieldType {
        if self.text { FieldType::Text } else { self.t.unwrap_or(FieldType::Text) }
    }
}

pub(crate) fn infer_type<'a>(values: impl Iterator<Item = &'a str>) -> FieldType {
    let mut t = TypeInference::default();
    values.for_each(|v| t.add(v));
    t.field_type()
}

/// A column that may hold WKT geometries, as the scan finds it.
#[derive(Debug, Clone, Default)]
struct WktCandidate {
    column: usize,
    /// Whether its first non-empty value is a geometry: `None` before any.
    is_wkt: Option<bool>,
    any: bool,
    lonlat: bool,
    /// The EWKT `SRID=n;` prefixes of its geometries.
    srid: SridScan,
}

/// The EWKT SRIDs of a WKT column's geometries, as the scan finds them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum SridScan {
    /// No geometry yet.
    #[default]
    Unseen,
    /// Every geometry is plain WKT (or `SRID=0;`, PostGIS's unknown SRID).
    Plain,
    /// Every geometry has this SRID.
    Same(u32),
    /// Geometries with different SRIDs, or with and without one.
    Mixed,
    /// A geometry whose `SRID=` prefix does not hold a valid SRID.
    Invalid,
}

impl SridScan {
    /// The state after the geometries of `other` followed this one's.
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Unseen, o) => o,
            (s, Self::Unseen) => s,
            (Self::Invalid, _) | (_, Self::Invalid) => Self::Invalid,
            (Self::Plain, Self::Plain) => Self::Plain,
            (Self::Same(a), Self::Same(b)) if a == b => self,
            _ => Self::Mixed,
        }
    }

    /// The state after a geometry with this SRID prefix.
    fn add(self, prefix: SridPrefix) -> Self {
        match (self, prefix) {
            (Self::Invalid, _) | (_, SridPrefix::Malformed) => Self::Invalid,
            (Self::Unseen | Self::Plain, SridPrefix::Absent) => Self::Plain,
            (Self::Unseen, SridPrefix::Srid(code)) => Self::Same(code),
            (Self::Same(a), SridPrefix::Srid(b)) if a == b => self,
            _ => Self::Mixed,
        }
    }
}

/// What a WKT column's EWKT SRIDs decide about the layer CRS.
enum SridCrs {
    /// Nothing: no SRIDs, or one that gives no EPSG CRS. Such an SRID is often a PostGIS custom
    /// `spatial_ref_sys` entry (a local or legacy code), whose definition only a `.prj` sidecar
    /// can supply, so the sidecar and, without one, the WGS 84 inference apply as for plain WKT.
    /// Different or malformed SRIDs are [`SridCrs::Unset`] instead: the rows contradict each
    /// other or cannot be read, so no CRS describes them all.
    Undecided,
    /// No CRS: different SRIDs, or a malformed one.
    Unset,
    /// The EPSG CRS of the one SRID.
    Epsg(SpatialRef),
}

impl SridCrs {
    /// Whether the SRIDs decide the CRS, so that neither a `.prj` sidecar nor the WGS 84
    /// inference applies.
    fn decides(&self) -> bool {
        !matches!(self, Self::Undecided)
    }
}

/// The EWKT `SRID=n;` prefix of a geometry's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SridPrefix {
    /// No prefix, or `SRID=0;` (PostGIS's unknown SRID).
    Absent,
    /// A nonzero SRID.
    Srid(u32),
    /// A prefix without a nonnegative integer SRID that fits a `u32`.
    Malformed,
}

/// The EWKT `SRID=n;` prefix of `text`.
fn ewkt_prefix_srid(text: &str) -> SridPrefix {
    let code = match super::wkt::split_srid_prefix(text) {
        None => return SridPrefix::Absent,
        Some((code, Some(_))) => code,
        Some((_, None)) => return SridPrefix::Malformed,
    };
    // Digits only, as PostGIS reads the prefix: no sign (`u32` parsing alone takes `+`) and no
    // whitespace around the code.
    if code.is_empty() || !code.bytes().all(|b| b.is_ascii_digit()) {
        return SridPrefix::Malformed;
    }
    match code.parse::<u32>() {
        Ok(0) => SridPrefix::Absent,
        Ok(code) => SridPrefix::Srid(code),
        Err(_) => SridPrefix::Malformed,
    }
}

/// What a scan of a CSV file's rows finds: the geometry columns, the field types, whether the
/// coordinates are longitudes and latitudes.
#[derive(Debug, Clone, Default)]
struct CsvScan {
    x_col: Option<usize>,
    y_col: Option<usize>,
    z_col: Option<usize>,
    wkt: Vec<WktCandidate>,
    types: Vec<TypeInference>,
    any_xy: bool,
    lonlat_xy: bool,
}

pub(super) fn in_lonlat(g: &Geometry) -> Option<bool> {
    g.bbox().map(|b| b.min_x >= -180.0 && b.max_x <= 180.0 && b.min_y >= -90.0 && b.max_y <= 90.0)
}

fn xy_point(get: impl Fn(usize) -> Option<String>, xc: usize, yc: usize, zc: Option<usize>) -> Option<Geometry> {
    match (get(xc).as_deref().and_then(parse_number), get(yc).as_deref().and_then(parse_number)) {
        (Some(x), Some(y)) => {
            let z = zc.and_then(&get).as_deref().and_then(parse_number);
            Some(Geometry::Point(Coord { x, y, z, m: None }))
        }
        _ => None,
    }
}

/// A field of a record, trimmed, as text (`None` when empty).
fn cell(r: &[Vec<u8>], i: usize, utf8: bool) -> Option<String> {
    let s = decode_field(r.get(i)?, utf8);
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_string())
}

impl CsvScan {
    fn start(&mut self, header: &[String], options: &CsvOptions) {
        self.types = vec![TypeInference::default(); header.len()];
        self.lonlat_xy = true;
        let default_names = options.x_possible_names.is_empty()
            && options.y_possible_names.is_empty()
            && options.z_possible_names.is_empty()
            && options.geom_possible_names.is_empty();
        if options.geom_possible_names.is_empty() && header.first().is_some_and(|h| geometry_marker(h, "__terrio_wkt")) {
            self.wkt = vec![WktCandidate { column: 0, is_wkt: None, any: false, lonlat: true, srid: SridScan::Unseen }];
        }
        if default_names && let Some(has_z) = marked_coordinates(header) {
            (self.x_col, self.y_col, self.z_col) = (Some(0), Some(1), has_z.then_some(2));
            return;
        }
        let wkt_candidates = || {
            header
                .iter()
                .enumerate()
                .filter(|(_, h)| matches_name(h, &options.geom_possible_names, GEOM_NAMES))
                .map(|(column, _)| WktCandidate { column, is_wkt: None, any: false, lonlat: true, srid: SridScan::Unseen })
                .collect::<Vec<_>>()
        };
        if !options.geom_possible_names.is_empty() {
            self.wkt = wkt_candidates();
        }
        let find = |patterns: &[String], defaults: &[&str]| header.iter().position(|h| matches_name(h, patterns, defaults));
        let mut x_col = find(&options.x_possible_names, X_NAMES);
        let mut y_col = find(&options.y_possible_names, Y_NAMES);
        if x_col.is_none() || y_col.is_none() {
            (x_col, y_col) = (None, None);
        }
        self.z_col = x_col.and_then(|_| find(&options.z_possible_names, Z_NAMES));
        (self.x_col, self.y_col) = (x_col, y_col);
        if x_col.is_none() && self.wkt.is_empty() {
            self.wkt = wkt_candidates();
        }
    }

    /// Adds records in order, spread over the threads: each takes a share, from `self`'s state
    /// before the batch, and the shares are merged in order. Returns whether every field is UTF-8.
    fn add_batch(&mut self, records: &[Vec<Vec<u8>>]) -> bool {
        let size = crate::par::chunk_len(records.len(), 16);
        let blank = self.blank();
        let parts = crate::par::map_range_coarse(records.len().div_ceil(size), |i| {
            let mut part = blank.clone();
            let share = &records[i * size..records.len().min((i + 1) * size)];
            let utf8 = share.iter().all(|r| r.iter().all(|f| std::str::from_utf8(f).is_ok()));
            share.iter().for_each(|r| part.add(r));
            (part, utf8)
        });
        let mut utf8 = true;
        for (part, ok) in &parts {
            utf8 &= ok;
            self.merge(part);
        }
        utf8
    }

    /// This scan's columns, before any row.
    fn blank(&self) -> Self {
        let wkt = self.wkt.iter().map(|c| WktCandidate { column: c.column, lonlat: true, ..Default::default() }).collect();
        Self {
            x_col: self.x_col,
            y_col: self.y_col,
            z_col: self.z_col,
            wkt,
            types: vec![TypeInference::default(); self.types.len()],
            any_xy: false,
            lonlat_xy: true,
        }
    }

    /// Adds what `later`, a scan of rows after this one's, found.
    fn merge(&mut self, later: &Self) {
        for (t, o) in self.types.iter_mut().zip(&later.types) {
            t.merge(o);
        }
        self.any_xy |= later.any_xy;
        self.lonlat_xy &= later.lonlat_xy;
        for (c, o) in self.wkt.iter_mut().zip(&later.wkt) {
            c.is_wkt = c.is_wkt.or(o.is_wkt);
            c.any |= o.any;
            c.lonlat &= o.lonlat;
            c.srid = c.srid.merge(o.srid);
        }
    }

    /// Adds a record (empty lines are skipped).
    fn add(&mut self, r: &[Vec<u8>]) {
        if r.len() == 1 && r[0].is_empty() {
            return;
        }
        // Field types, from the values as text: the separators and quotes are ASCII, so the
        // encoding does not change what they hold.
        for (t, f) in self.types.iter_mut().zip(r) {
            t.add(&String::from_utf8_lossy(f));
        }
        let get = |i: usize| cell(r, i, true);
        if let (Some(xc), Some(yc)) = (self.x_col, self.y_col)
            && let Some(g) = xy_point(get, xc, yc, self.z_col)
        {
            self.any_xy = true;
            self.lonlat_xy &= in_lonlat(&g).unwrap_or(true);
        }
        for c in &mut self.wkt {
            let Some(v) = r.get(c.column).map(|f| String::from_utf8_lossy(f)) else { continue };
            let v = v.trim();
            if v.is_empty() {
                continue;
            }
            let g = super::wkt::parse(v);
            if c.is_wkt.is_none() {
                c.is_wkt = Some(g.is_some());
            }
            let prefix = ewkt_prefix_srid(v);
            match g {
                Some(g) => {
                    c.any = true;
                    c.lonlat &= in_lonlat(&g).unwrap_or(true);
                    c.srid = c.srid.add(prefix);
                }
                // A cell that does not parse still declares an SRID when it has a prefix; other
                // text (`n/a`) does not count.
                None if prefix != SridPrefix::Absent => c.srid = c.srid.add(prefix),
                None => {}
            }
        }
    }

    /// The layer the rows make (without features), and their decoder.
    fn finish(mut self, header: Vec<String>, name: &str, options: &CsvOptions, utf8: bool) -> RowDecoder {
        let header = unique_column_names(header);
        // An entirely blank writer-owned marker denotes null geometry. Ordinary WKT
        // candidates must contain geometries; other values remain attributes.
        let marked = options.geom_possible_names.is_empty() && header.first().is_some_and(|h| geometry_marker(h, "__terrio_wkt"));
        let wkt = self.wkt.iter().find(|c| c.is_wkt == Some(true) || (marked && c.column == 0 && c.is_wkt.is_none()));
        let wkt_col = wkt.map(|c| c.column);
        if wkt_col.is_some() {
            (self.x_col, self.y_col, self.z_col) = (None, None, None);
        }
        let geom_cols: Vec<usize> = [self.x_col, self.y_col, self.z_col, wkt_col].into_iter().flatten().collect();
        let mut layer = Layer::new(name);
        let mut fields = Vec::new();
        for (i, h) in header.iter().enumerate() {
            if !options.keep_geom_columns && geom_cols.contains(&i) {
                continue;
            }
            let t = if !options.autodetect_type || Some(i) == wkt_col { FieldType::Text } else { self.types[i].field_type() };
            layer.add_field(FieldDef::new(h.clone(), t));
            fields.push((i, t));
        }
        if self.x_col.is_some() {
            layer.geom_type = Some(GeometryType::Point);
        }
        let (has_geometry, lonlat) = match wkt {
            _ if self.x_col.is_some() => (self.any_xy, self.lonlat_xy),
            Some(c) => (c.any, c.lonlat),
            None => (false, true),
        };
        // EWKT geometries that all carry one SRID give the layer that EPSG CRS (a terrio
        // extension: GDAL 3.12.1's CSV driver ignores EWKT as invalid WKT).
        let srid = wkt.map_or(SridScan::Unseen, |c| c.srid);
        // An explicit CRS comes first: the SRIDs then decide nothing and are not reported. Without
        // geometries, as for a `.prj` sidecar, they decide nothing either.
        let srid = if options.crs.is_some() || !has_geometry { SridScan::Unseen } else { srid };
        let srid_crs = match srid {
            SridScan::Same(code) => match SpatialRef::from_epsg(code) {
                Ok(crs) => SridCrs::Epsg(crs),
                Err(e) => {
                    crate::warnings::warn(format!(
                        "CSV: the geometries' SRID {code} gives no EPSG CRS ({e}); the layer CRS is not taken from it (a .prj sidecar or the WGS 84 inference may apply instead)"
                    ));
                    SridCrs::Undecided
                }
            },
            SridScan::Mixed => {
                crate::warnings::warn(
                    "CSV: the WKT column's geometries have different EWKT SRIDs, or some have none; the layer CRS is not set".into(),
                );
                SridCrs::Unset
            }
            SridScan::Invalid => {
                crate::warnings::warn(
                    "CSV: an EWKT SRID= prefix in the WKT column is not a valid SRID (an integer that fits a u32); the layer CRS is not set"
                        .into(),
                );
                SridCrs::Unset
            }
            SridScan::Unseen | SridScan::Plain => SridCrs::Undecided,
        };
        // SRIDs that decide leave neither a `.prj` sidecar nor the WGS 84 inference to apply.
        let srids_decide_crs = srid_crs.decides();
        match (&options.crs, srid_crs) {
            (Some(crs), _) => crs.apply_to_layer(&mut layer),
            (None, SridCrs::Epsg(crs)) => crs.apply_to_layer(&mut layer),
            (None, SridCrs::Unset) => {}
            (None, SridCrs::Undecided) if has_geometry && lonlat => layer.set_crs_epsg(Some(4326)),
            (None, SridCrs::Undecided) => {}
        }
        RowDecoder { layer, fields, x_col: self.x_col, y_col: self.y_col, z_col: self.z_col, wkt_col, utf8, has_geometry, srids_decide_crs }
    }
}

/// Decodes CSV records into features.
struct RowDecoder {
    layer: Layer,
    fields: Vec<(usize, FieldType)>,
    x_col: Option<usize>,
    y_col: Option<usize>,
    z_col: Option<usize>,
    wkt_col: Option<usize>,
    utf8: bool,
    has_geometry: bool,
    /// Whether the geometries' EWKT SRIDs decide the layer CRS: one SRID sets it, different
    /// ones leave it unset. A `.prj` sidecar is then not read.
    srids_decide_crs: bool,
}

impl RowDecoder {
    /// The feature of a record; `None` for an empty line.
    fn feature(&self, fid: u64, r: &[Vec<u8>]) -> Option<Feature> {
        if r.len() == 1 && r[0].is_empty() {
            return None;
        }
        let get = |i: usize| cell(r, i, self.utf8);
        let geometry = match (self.x_col, self.y_col, self.wkt_col) {
            (Some(xc), Some(yc), _) => xy_point(get, xc, yc, self.z_col),
            (_, _, Some(wc)) => get(wc).as_deref().and_then(super::wkt::parse),
            _ => None,
        };
        let attributes = self.fields.iter().map(|&(i, t)| get(i).map_or(FieldValue::Null, |v| value(&v, t))).collect();
        Some(Feature { fid, geometry, attributes })
    }
}

fn detect_separator(line: &str) -> u8 {
    let mut counts = [(b',', 0), (b';', 0), (b'\t', 0), (b'|', 0)];
    let mut quoted = false;
    for b in line.bytes() {
        if b == b'"' {
            quoted = !quoted;
        } else if !quoted && let Some(c) = counts.iter_mut().find(|c| c.0 == b) {
            c.1 += 1;
        }
    }
    counts.iter().max_by_key(|c| c.1).filter(|c| c.1 > 0).map_or(b',', |c| c.0)
}

/// CSV records (RFC 4180: quoted fields may hold separators, quotes and newlines), read from a
/// byte stream: each record's fields as bytes.
struct Records<R: std::io::Read> {
    r: R,
    buf: Vec<u8>,
    pos: usize,
    len: usize,
    eof: bool,
    sep: u8,
}

impl<R: std::io::Read> Records<R> {
    fn new(r: R, sep: u8) -> Self {
        Self { r, buf: vec![0; 1 << 16], pos: 0, len: 0, eof: false, sep }
    }

    fn fill(&mut self) -> Result<bool> {
        if self.pos < self.len {
            return Ok(true);
        }
        if self.eof {
            return Ok(false);
        }
        self.len = loop {
            match self.r.read(&mut self.buf) {
                Ok(n) => break n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        };
        self.pos = 0;
        self.eof = self.len == 0;
        Ok(!self.eof)
    }

    fn peek(&mut self) -> Result<Option<u8>> {
        Ok(if self.fill()? { Some(self.buf[self.pos]) } else { None })
    }

    /// The next record; `None` at the end of the file.
    fn next_record(&mut self) -> Result<Option<Vec<Vec<u8>>>> {
        if !self.fill()? {
            return Ok(None);
        }
        let mut fields = Vec::new();
        let mut field = Vec::new();
        // Whether `field` holds nothing but whitespace: only then does a quote open a quoted
        // field (anywhere else in a field it is a literal character).
        let mut blank = true;
        let mut quoted = false;
        let add = |field: &mut Vec<u8>, blank: &mut bool, bytes: &[u8]| {
            *blank = *blank && bytes.iter().all(u8::is_ascii_whitespace);
            field.extend_from_slice(bytes);
        };
        // Whole runs of ordinary bytes are copied at a time.
        loop {
            if !self.fill()? {
                break;
            }
            let rest = &self.buf[self.pos..self.len];
            if quoted {
                let Some(q) = memchr::memchr(b'"', rest) else {
                    add(&mut field, &mut blank, rest);
                    self.pos = self.len;
                    continue;
                };
                add(&mut field, &mut blank, &rest[..q]);
                self.pos += q + 1;
                if self.peek()? == Some(b'"') {
                    add(&mut field, &mut blank, b"\"");
                    self.pos += 1;
                } else {
                    quoted = false;
                }
                continue;
            }
            let end = memchr::memchr3(self.sep, b'\n', b'\r', rest).unwrap_or(rest.len());
            let run = &rest[..end];
            if blank
                && let Some(i) = run.iter().position(|b| !b.is_ascii_whitespace())
                && run[i] == b'"'
            {
                field.clear();
                quoted = true;
                self.pos += i + 1;
                continue;
            }
            add(&mut field, &mut blank, run);
            self.pos += end;
            if end == rest.len() {
                continue;
            }
            let b = self.buf[self.pos];
            self.pos += 1;
            if b == b'"' && blank {
                // A quote separator still opens a quoted field where a quote may.
                field.clear();
                quoted = true;
            } else if b == self.sep {
                fields.push(std::mem::take(&mut field));
                blank = true;
            } else {
                if b == b'\r' && self.peek()? == Some(b'\n') {
                    self.pos += 1;
                }
                break;
            }
        }
        fields.push(field);
        Ok(Some(fields))
    }
}

pub(super) fn parse_number(s: &str) -> Option<f64> {
    s.trim().parse::<f64>().ok().filter(|v| v.is_finite())
}

pub(super) fn is_integer(s: &str) -> bool {
    let d = s.strip_prefix(['-', '+']).unwrap_or(s);
    !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()) && s.parse::<i64>().is_ok()
}

pub(super) fn is_real(s: &str) -> bool {
    // Plain decimal notation only, as GDAL detects it: no "nan", "inf" or hex.
    !s.is_empty() && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'.' | b'-' | b'+' | b'e' | b'E')) && s.parse::<f64>().is_ok()
}

fn is_date(s: &str) -> bool {
    is_date_bytes(s.as_bytes())
}

fn is_date_bytes(b: &[u8]) -> bool {
    b.len() == 10 && b[4] == b'-' && b[7] == b'-' && b.iter().enumerate().all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
}

fn is_datetime(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 19
        && is_date_bytes(&b[..10])
        && (b[10] == b'T' || b[10] == b' ')
        && b[13] == b':'
        && b[16] == b':'
        && [11, 12, 14, 15, 17, 18].iter().all(|&i| b[i].is_ascii_digit())
}

fn value(v: &str, t: FieldType) -> FieldValue {
    match t {
        FieldType::Integer => v.parse().map_or_else(|_| FieldValue::Text(v.into()), FieldValue::Integer),
        FieldType::Float => v.parse().map_or_else(|_| FieldValue::Text(v.into()), FieldValue::Float),
        FieldType::Date => FieldValue::Date(v.into()),
        FieldType::DateTime => FieldValue::DateTime(v.into()),
        _ => FieldValue::Text(v.into()),
    }
}

/// Writes a layer as CSV.
pub fn write(layer: &Layer, path: &str, options: &CsvOptions) -> Result<()> {
    std::fs::write(path, to_string(layer, &file_options(path, options))?)?;
    Ok(())
}

/// Encodes a layer as CSV text.
pub fn to_string(layer: &Layer, options: &CsvOptions) -> Result<String> {
    let enc = CsvEncoder::new(layer, &super::profile::LayerProfile::of(layer), options)?;
    let mut out = enc.header();
    enc.rows(&layer.features, &mut out);
    Ok(out)
}

/// Encodes the features of a layer as CSV rows, with the geometry columns its profile decides.
pub(crate) struct CsvEncoder {
    sep: char,
    mode: CsvGeometry,
    /// The `SRID=n;` prefix of each geometry, for [`CsvGeometry::AsEwkt`].
    srid_prefix: String,
    has_z: bool,
    header: Vec<String>,
    fields: usize,
}

impl CsvEncoder {
    /// An encoder for the features of `layer` (its fields), which `profile` describes.
    pub(crate) fn new(layer: &Layer, profile: &super::profile::LayerProfile, options: &CsvOptions) -> Result<Self> {
        let sep = options.separator.unwrap_or(b',') as char;
        let mode = if profile.no_geometry() { CsvGeometry::None } else { options.geometry };
        let has_z = mode == CsvGeometry::AsXy && profile.geometry.has_z;
        if mode == CsvGeometry::AsXy && profile.geometry.non_point {
            return Err(Error::InvalidArgument("CSV: writing geometries as X/Y columns needs a point layer".into()));
        }
        let srid_prefix = if mode == CsvGeometry::AsEwkt { format!("SRID={};", ewkt_srid(layer)?) } else { String::new() };
        // EWKT records the CRS as its EPSG code.
        if !matches!(mode, CsvGeometry::None | CsvGeometry::AsEwkt) && !SpatialRef::from_layer(layer).is_unknown() {
            crate::warnings::warn("CSV does not store this layer's CRS or write a .prj sidecar: supply a matching .prj or use a format that stores CRS definitions".into());
        }
        let mut header: Vec<String> = match mode {
            CsvGeometry::AsWkt | CsvGeometry::AsEwkt => vec!["WKT".into()],
            CsvGeometry::AsXy if has_z => vec!["X".into(), "Y".into(), "Z".into()],
            CsvGeometry::AsXy => vec!["X".into(), "Y".into()],
            CsvGeometry::None => vec![],
        };
        // Geometry inference is case-insensitive, whereas distinct attribute names are not.
        let occupied: HashSet<String> = layer.schema.fields().iter().map(|f| f.name.trim().to_ascii_lowercase()).collect();
        match mode {
            CsvGeometry::AsWkt | CsvGeometry::AsEwkt
                if occupied.contains("wkt")
                    || (X_NAMES.iter().any(|name| occupied.contains(*name)) && Y_NAMES.iter().any(|name| occupied.contains(*name))) =>
            {
                header = vec![available_column_name("__terrio_wkt", |s| occupied.contains(s))];
            }
            CsvGeometry::AsXy if ["x", "y", "z"].iter().any(|s| occupied.contains(*s)) => {
                let base = if has_z { "__terrio_xy3" } else { "__terrio_xy2" };
                let axes = if has_z { &["x", "y", "z"][..] } else { &["x", "y"][..] };
                let stem = available_column_name(base, |s| axes.iter().any(|axis| occupied.contains(&format!("{s}_{axis}"))));
                header = axes.iter().map(|axis| format!("{stem}_{axis}")).collect();
            }
            _ => {}
        }
        header.extend(layer.schema.fields().iter().map(|f| f.name.clone()));
        let header = unique_column_names(header);
        Ok(Self { sep, mode, srid_prefix, has_z, header, fields: layer.schema.len() })
    }

    /// The header line.
    pub(crate) fn header(&self) -> String {
        let mut out = String::new();
        push_row(&mut out, self.header.iter().map(String::as_str), self.sep);
        out
    }

    /// Appends the rows of features.
    pub(crate) fn rows(&self, features: &[Feature], out: &mut String) {
        let (mode, has_z, sep) = (self.mode, self.has_z, self.sep);
        let mut cells: Vec<String> = Vec::new();
        for f in features {
            cells.clear();
            match (mode, &f.geometry) {
                (CsvGeometry::AsWkt, g) => cells.push(g.as_ref().map(super::wkt::format).unwrap_or_default()),
                // A null geometry stays an empty cell, which `COPY ... CSV` loads as NULL.
                (CsvGeometry::AsEwkt, g) => {
                    cells.push(g.as_ref().map(|g| format!("{}{}", self.srid_prefix, super::wkt::format(g))).unwrap_or_default())
                }
                (CsvGeometry::AsXy, Some(Geometry::Point(c))) => {
                    cells.push(fmt_f64(c.x));
                    cells.push(fmt_f64(c.y));
                    if has_z {
                        cells.push(c.z.map(fmt_f64).unwrap_or_default());
                    }
                }
                (CsvGeometry::AsXy, _) => cells.extend(std::iter::repeat_n(String::new(), if has_z { 3 } else { 2 })),
                (CsvGeometry::None, _) => {}
            }
            for i in 0..self.fields {
                cells.push(match f.attributes.get(i).unwrap_or(&FieldValue::Null) {
                    FieldValue::Null => String::new(),
                    FieldValue::Integer(v) => v.to_string(),
                    FieldValue::Float(v) => fmt_f64(*v),
                    FieldValue::Text(s) | FieldValue::Date(s) | FieldValue::DateTime(s) => s.clone(),
                    FieldValue::Boolean(b) => (if *b { "1" } else { "0" }).into(),
                    FieldValue::Blob(b) => b.iter().map(|x| format!("{x:02X}")).collect(),
                });
            }
            push_row(out, cells.iter().map(String::as_str), sep);
        }
    }
}

/// The SRID that [`CsvGeometry::AsEwkt`] writes: the EPSG code of the layer CRS.
fn ewkt_srid(layer: &Layer) -> Result<u32> {
    let crs = SpatialRef::from_layer(layer);
    if crs.is_unknown() {
        return Err(Error::InvalidArgument(
            "CSV GEOMETRY=AS_EWKT needs a layer CRS with an EPSG code, and this layer has no CRS: assign one (CLI: --a-srs) or write GEOMETRY=AS_WKT".into(),
        ));
    }
    match crs.authority() {
        Some(("EPSG", code)) => Ok(code),
        _ => Err(Error::InvalidArgument(format!(
            "CSV GEOMETRY=AS_EWKT needs a layer CRS with an EPSG code, and {} has none: reproject to an EPSG CRS (CLI: --t-srs) or write GEOMETRY=AS_WKT",
            crs.label()
        ))),
    }
}

fn fmt_f64(v: f64) -> String {
    format!("{v}")
}

fn push_row<'a>(out: &mut String, cells: impl Iterator<Item = &'a str>, sep: char) {
    for (i, c) in cells.enumerate() {
        if i > 0 {
            out.push(sep);
        }
        if c.contains([sep, '"', '\n', '\r']) || c.starts_with(' ') || c.ends_with(' ') {
            out.push('"');
            out.push_str(&c.replace('"', "\"\""));
            out.push('"');
        } else {
            out.push_str(c);
        }
    }
    out.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boolean_options_read_gdal_words_untrimmed() {
        for (word, expected) in
            [("YES", true), ("true", true), ("On", true), ("1", true), ("NO", false), ("False", false), ("off", false), ("0", false)]
        {
            let mut o = CsvOptions { autodetect_type: !expected, keep_geom_columns: !expected, ..Default::default() };
            assert!(o.set("AUTODETECT_TYPE", word).unwrap() && o.set("KEEP_GEOM_COLUMNS", word).unwrap());
            assert_eq!((o.autodetect_type, o.keep_geom_columns), (expected, expected), "{word}");
        }
        // An unknown word, an empty one or a padded one is false, not an error.
        for word in ["", "y", "2", "maybe", " YES", "YES "] {
            let mut o = CsvOptions { autodetect_type: true, keep_geom_columns: true, ..Default::default() };
            assert!(o.set("AUTODETECT_TYPE", word).unwrap() && o.set("KEEP_GEOM_COLUMNS", word).unwrap());
            assert_eq!((o.autodetect_type, o.keep_geom_columns), (false, false), "{word:?}");
        }
    }

    #[test]
    fn geometry_exports_warn_once_when_crs_is_not_stored() {
        let layer = super::super::geojson::parse(br#"{"type":"Point","coordinates":[12,34]}"#, "points").unwrap();
        crate::warnings::take();
        to_string(&layer, &Default::default()).unwrap();
        let warnings = crate::warnings::take();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("CSV does not store this layer's CRS"));
        to_string(&layer, &CsvOptions { geometry: CsvGeometry::None, ..Default::default() }).unwrap();
        assert!(crate::warnings::take().is_empty());
    }

    /// A layer in EPSG:2180 with a polygon and a null geometry.
    fn epsg_2180_polygon_layer() -> Layer {
        let options = CsvOptions { keep_geom_columns: false, ..Default::default() };
        let mut layer =
            parse("WKT,id\n\"POLYGON ((500000 300000,500100 300000,500100 300100,500000 300000))\",1\n,2\n", "parcels", &options).unwrap();
        SpatialRef::from_epsg(2180).unwrap().apply_to_layer(&mut layer);
        layer
    }

    #[test]
    fn ewkt_writes_the_epsg_code_as_srid_without_the_crs_warning() {
        let layer = epsg_2180_polygon_layer();
        let options = CsvOptions { geometry: CsvGeometry::AsEwkt, ..Default::default() };
        crate::warnings::take();
        let text = to_string(&layer, &options).unwrap();
        assert!(crate::warnings::take().is_empty());
        // A null geometry stays an empty cell, which COPY ... CSV loads as NULL.
        assert_eq!(text, "WKT,id\n\"SRID=2180;POLYGON ((500000 300000,500100 300000,500100 300100,500000 300000))\",1\n,2\n");
        let back = parse(&text, "parcels", &Default::default()).unwrap();
        assert!(crate::warnings::take().is_empty());
        assert_eq!(back.crs_epsg(), Some(2180));
        assert_eq!(back.features[0].geometry, layer.features[0].geometry);
        assert_eq!(back.features[1].geometry, None);
        // AS_WKT keeps warning that the CRS is lost.
        to_string(&layer, &Default::default()).unwrap();
        assert_eq!(crate::warnings::take().len(), 1);
    }

    #[test]
    fn ewkt_option_parses_and_xlsx_refuses_it() {
        let mut options = CsvOptions::default();
        assert!(options.set("geometry", "as_ewkt").unwrap());
        assert_eq!(options.geometry, CsvGeometry::AsEwkt);
        let error = options.set("GEOMETRY", "AS_EWKB").unwrap_err().to_string();
        assert!(error.contains("AS_EWKT"), "{error}");
        #[cfg(feature = "xlsx")]
        {
            let xlsx = crate::XlsxOptions { geometry: CsvGeometry::AsEwkt, ..Default::default() };
            let mut layer = epsg_2180_polygon_layer();
            let error = super::super::xlsx::geometry_header(&layer, &xlsx).unwrap_err().to_string();
            assert!(error.contains("AS_EWKT is a CSV option"), "{error}");
            // Also when every geometry is null.
            layer.features.iter_mut().for_each(|f| f.geometry = None);
            assert!(super::super::xlsx::geometry_header(&layer, &xlsx).is_err());
        }
    }

    #[test]
    fn ewkt_refuses_a_layer_crs_without_an_epsg_code() {
        let options = CsvOptions { geometry: CsvGeometry::AsEwkt, ..Default::default() };
        let mut layer = epsg_2180_polygon_layer();
        layer.set_crs_epsg(None);
        layer.set_crs_wkt(None);
        let error = to_string(&layer, &options).unwrap_err().to_string();
        assert!(error.contains("has no CRS"), "{error}");
        SpatialRef::parse("+proj=tmerc +lat_0=0 +lon_0=7.3 +k=0.9999 +x_0=400000 +y_0=0 +ellps=GRS80 +units=m +no_defs")
            .unwrap()
            .apply_to_layer(&mut layer);
        let error = to_string(&layer, &options).unwrap_err().to_string();
        assert!(error.contains("needs a layer CRS with an EPSG code"), "{error}");
        // A layer without geometries writes no geometry column and needs no CRS.
        let table = parse("id\n1\n", "table", &Default::default()).unwrap();
        assert_eq!(to_string(&table, &options).unwrap(), "id\n1\n");
    }

    #[test]
    fn ewkt_srids_set_the_layer_crs_only_when_they_agree() {
        // The SRID takes precedence over the longitude/latitude inference of WGS 84.
        let l = parse("WKT,id\nSRID=4258;POINT (19 52),1\nsrid=4258;POINT (20 51),2\n", "t", &Default::default()).unwrap();
        assert_eq!(l.crs_epsg(), Some(4258));
        assert_eq!(l.features[1].geometry, Some(Geometry::point(20., 51.)));
        // SRID=0 is PostGIS's unknown SRID: plain WKT.
        let l = parse("WKT\nSRID=0;POINT (19 52)\n", "t", &Default::default()).unwrap();
        assert_eq!(l.crs_epsg(), Some(4326));
        crate::warnings::take();
        for mixed in [
            "WKT\nSRID=2180;POINT (1 2)\nSRID=4326;POLYGON ((1 2\n",
            "WKT\nSRID=2180;POINT (1 2)\nSRID=2177;POINT (1 2)\n",
            "WKT\nSRID=2180;POINT (1 2)\nPOINT (1 2)\n",
        ] {
            let l = parse(mixed, "t", &Default::default()).unwrap();
            assert_eq!(l.crs_epsg(), None, "{mixed}");
            assert_eq!(l.features.len(), 2);
            let warnings = crate::warnings::take();
            assert!(warnings.len() == 1 && warnings[0].contains("different EWKT SRIDs"), "{warnings:?}");
        }
        // SRID prefixes without geometries give no CRS.
        for text in ["WKT\nSRID=2180;\n", "__terrio_wkt\nSRID=2180;\n"] {
            assert_eq!(parse(text, "t", &Default::default()).unwrap().crs_epsg(), None, "{text}");
        }
        crate::warnings::take();
        // Other text that does not parse leaves one SRID deciding.
        assert_eq!(parse("WKT\nSRID=2180;POINT (1 2)\nn/a\n", "t", &Default::default()).unwrap().crs_epsg(), Some(2180));
        assert!(crate::warnings::take().is_empty());
        // An unknown code falls back to the inference without an SRID.
        let l = parse("WKT\nSRID=999999;POINT (1 2)\n", "t", &Default::default()).unwrap();
        assert_eq!(l.crs_epsg(), Some(4326));
        assert!(crate::warnings::take()[0].contains("gives no EPSG CRS"));
        // A malformed prefix declares an SRID it does not give: no CRS, with a warning.
        for malformed in [
            "WKT\nSRID=2180.0;POINT (1 2)\n",
            "WKT\nSRID=abc;POINT (1 2)\n",
            "WKT\nSRID=+2180;POINT (1 2)\n",
            "WKT\nSRID= 2180;POINT (1 2)\n",
            "WKT\nSRID=99999999999;POINT (1 2)\n",
            // The second row does not parse, but its prefix still declares a bad SRID.
            "WKT\nSRID=2180;POINT (1 2)\nSRID=abcPOINT (3 4)\n",
        ] {
            let l = parse(malformed, "t", &Default::default()).unwrap();
            assert_eq!(l.crs_epsg(), None, "{malformed}");
            assert!(l.features[0].geometry.is_some(), "{malformed}");
            assert!(crate::warnings::take().iter().any(|w| w.contains("not a valid SRID")), "{malformed}");
        }
        // An explicit CRS takes precedence, and the SRIDs are then not reported.
        let options = CsvOptions { crs: Some(SpatialRef::from_epsg(2177).unwrap()), ..Default::default() };
        crate::warnings::take();
        for text in [
            "WKT\nSRID=2180;POINT (1 2)\n",
            "WKT\nSRID=2180;POINT (1 2)\nSRID=2177;POINT (1 2)\n",
            "WKT\nSRID=abc;POINT (1 2)\n",
            "WKT\nSRID=999999;POINT (1 2)\n",
        ] {
            assert_eq!(parse(text, "t", &options).unwrap().crs_epsg(), Some(2177), "{text}");
            assert!(crate::warnings::take().is_empty(), "{text}");
        }
    }

    #[test]
    fn ewkt_srid_takes_precedence_over_a_prj_file() {
        let dir = tempfile::tempdir().unwrap();
        let csv = dir.path().join("parcels.csv");
        std::fs::write(&csv, "WKT,id\nSRID=2180;POINT (500000 300000),1\n").unwrap();
        std::fs::write(dir.path().join("parcels.prj"), SpatialRef::from_epsg(32633).unwrap().to_wkt().unwrap()).unwrap();
        let read_file = |text: &str| {
            std::fs::write(&csv, text).unwrap();
            read(csv.to_str().unwrap(), &CsvOptions::default()).unwrap().crs_epsg()
        };
        assert_eq!(read(csv.to_str().unwrap(), &CsvOptions::default()).unwrap().crs_epsg(), Some(2180));
        // Different SRIDs leave the CRS unset rather than taking the sidecar's.
        std::fs::write(&csv, "WKT,id\nSRID=2180;POINT (500000 300000),1\nSRID=4326;POINT (10 46),2\n").unwrap();
        crate::warnings::take();
        assert_eq!(read(csv.to_str().unwrap(), &CsvOptions::default()).unwrap().crs_epsg(), None);
        assert!(crate::warnings::take().iter().any(|w| w.contains("different EWKT SRIDs")));
        // So do a mix of prefixed and plain WKT, and a malformed prefix.
        for text in
            ["WKT,id\nSRID=2180;POINT (500000 300000),1\nPOINT (500000 300000),2\n", "WKT,id\nSRID=2180.0;POINT (500000 300000),1\n"]
        {
            assert_eq!(read_file(text), None, "{text}");
            assert!(!crate::warnings::take().is_empty(), "{text}");
        }
        // An unknown SRID is ignored, so the sidecar applies as without one.
        std::fs::write(&csv, "WKT,id\nSRID=999999;POINT (500000 300000),1\n").unwrap();
        assert_eq!(read(csv.to_str().unwrap(), &CsvOptions::default()).unwrap().crs_epsg(), Some(32633));
        crate::warnings::take();
    }

    #[test]
    fn reads_long_multibyte_text() {
        // Byte 10 of this name falls inside a character; the date check must not slice there (#159).
        let l = parse("id,name\n1,東京都千代田区\n", "t", &CsvOptions::default()).unwrap();
        assert_eq!(l.schema.fields()[1].field_type, FieldType::Text);
        assert_eq!(l.features[0].attributes[1], FieldValue::Text("東京都千代田区".into()));
    }

    #[test]
    fn text_that_is_not_ascii_does_not_split_at_a_fixed_byte() {
        // Byte 10 falls inside "é": the date check must not slice the text there.
        let text = "id,when\n1,2020-01-0\u{e9} 10:20:30\n2,2020-01-01 10:20:30\n";
        let l = parse(text, "t", &CsvOptions::default()).unwrap();
        assert_eq!(l.schema.fields()[1].field_type, FieldType::Text);
        assert_eq!(l.features[0].attributes[1], FieldValue::Text("2020-01-0\u{e9} 10:20:30".into()));
    }

    #[test]
    fn reads_points_from_lon_lat_columns() {
        let text =
            "id,Longitude,Latitude,name,when\n1,-122.5,45.25,\"A, quoted\",2024-01-02\n2,10,-20.5,\"say \"\"hi\"\"\",2024-01-03T10:00:00\n";
        let l = parse(text, "pts", &CsvOptions::default()).unwrap();
        assert_eq!(l.len(), 2);
        assert_eq!(l.crs_epsg(), Some(4326));
        let types: Vec<FieldType> = l.schema.fields().iter().map(|f| f.field_type).collect();
        assert_eq!(types, [FieldType::Integer, FieldType::Float, FieldType::Float, FieldType::Text, FieldType::DateTime]);
        assert_eq!(l.features[0].geometry, Some(Geometry::point(-122.5, 45.25)));
        assert_eq!(l.features[0].attributes[3], FieldValue::Text("A, quoted".into()));
        assert_eq!(l.features[1].attributes[3], FieldValue::Text("say \"hi\"".into()));
    }

    /// GDAL 3.12 numbers data records from one, including across stream batches.
    #[test]
    fn feature_ids_start_after_the_header() {
        let text = "name,WKT\none,POINT (1 2)\ntwo,POINT (3 4)\n";
        let options = CsvOptions::default();
        let layer = parse(text, "points", &options).unwrap();
        assert_eq!(layer.features.iter().map(|f| f.fid).collect::<Vec<_>>(), [1, 2]);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("points.csv");
        std::fs::write(&path, text).unwrap();
        let mut stream = CsvStream::open(path.to_str().unwrap(), &options).unwrap();
        assert_eq!(stream.next_rows(1).unwrap().unwrap()[0].fid, 1);
        assert_eq!(stream.next_rows(1).unwrap().unwrap()[0].fid, 2);
    }

    #[test]
    fn reads_wkt_and_projected_coordinates() {
        let text = "WKT;value\n\"POLYGON ((500000 4000000,500100 4000000,500100 4000100,500000 4000000))\";1.5\n;2\n";
        let l = parse(text, "polys", &CsvOptions::default()).unwrap();
        assert_eq!(l.crs_epsg(), None);
        assert!(matches!(l.features[0].geometry, Some(Geometry::Polygon { .. })));
        assert_eq!(l.features[1].geometry, None);
        assert_eq!(l.schema.fields()[1].field_type, FieldType::Float);
        // A "geometry" column of other values stays an attribute.
        let l = parse("geometry,x2\nround,1\n", "t", &CsvOptions::default()).unwrap();
        assert!(l.features[0].geometry.is_none());
    }

    #[test]
    fn writes_wkt_and_xy() {
        let l = parse("lon,lat,name\n1.5,2,a b\n3,4,\"c,d\"\n", "pts", &CsvOptions::default()).unwrap();
        let wkt = to_string(&l, &CsvOptions::default()).unwrap();
        assert_eq!(wkt, "__terrio_wkt,lon,lat,name\nPOINT (1.5 2),1.5,2,a b\nPOINT (3 4),3,4,\"c,d\"\n");
        let xy = to_string(&l, &CsvOptions { geometry: CsvGeometry::AsXy, ..Default::default() }).unwrap();
        assert_eq!(xy, "X,Y,lon,lat,name\n1.5,2,1.5,2,a b\n3,4,3,4,\"c,d\"\n");
        let opts = CsvOptions { keep_geom_columns: false, ..Default::default() };
        let l = parse("WKT,name\nPOINT (1.5 2),a b\n", "pts", &opts).unwrap();
        assert_eq!(to_string(&l, &opts).unwrap(), "WKT,name\nPOINT (1.5 2),a b\n");
    }

    #[test]
    fn explicit_wkt_preference_keeps_xy_fallback_and_marker_overrides() {
        let selected = CsvOptions { geom_possible_names: vec!["shape".into()], ..Default::default() };
        for value in ["A", "42", ""] {
            let layer = parse(&format!("shape,lon,lat\n{value},12,34\n"), "fallback", &selected).unwrap();
            assert_eq!(layer.features[0].geometry, Some(Geometry::point(12., 34.)));
        }
        let text = "shape,lon,lat\n\"LINESTRING (1 2,3 4)\",12,34\n";
        let line = super::super::wkt::parse("LINESTRING (1 2,3 4)");
        assert_eq!(parse(text, "selected", &selected).unwrap().features[0].geometry, line);
        for options in [
            CsvOptions::default(),
            CsvOptions { x_possible_names: vec!["lon".into()], ..Default::default() },
            CsvOptions { y_possible_names: vec!["lat".into()], ..Default::default() },
            CsvOptions { z_possible_names: vec!["height".into()], ..Default::default() },
        ] {
            let marked = text.replacen("shape", "__terrio_wkt", 1);
            assert_eq!(parse(&marked, "marker", &options).unwrap().features[0].geometry, line);
            let non_wkt = "__terrio_wkt,lon,lat\nnote,12,34\n";
            assert_eq!(parse(non_wkt, "fallback", &options).unwrap().features[0].geometry, Some(Geometry::point(12., 34.)));
            let null_geometry = "__terrio_wkt,lon,lat\n,12,34\n";
            assert!(parse(null_geometry, "null", &options).unwrap().features[0].geometry.is_none());
        }
        let selected = CsvOptions { keep_geom_columns: false, ..selected };
        let layer = parse(text, "selected", &selected).unwrap();
        assert_eq!(layer.schema.fields().iter().map(|field| field.name.as_str()).collect::<Vec<_>>(), ["lon", "lat"]);
    }

    #[test]
    fn reads_the_crs_of_a_prj_file() {
        // GDAL's CSV driver reads a .prj next to the file (CREATE_CSVT=YES writes one).
        let dir = tempfile::tempdir().unwrap();
        let csv = dir.path().join("utm.csv");
        std::fs::write(&csv, "WKT,id\nPOINT (500000 4000000),1\n").unwrap();
        let path = csv.to_str().unwrap();
        assert_eq!(read(path, &CsvOptions::default()).unwrap().crs_epsg(), None);
        std::fs::write(dir.path().join("utm.prj"), SpatialRef::from_epsg(32633).unwrap().to_wkt().unwrap()).unwrap();
        assert_eq!(read(path, &CsvOptions::default()).unwrap().crs_epsg(), Some(32633));
        // Without geometries, no CRS.
        std::fs::write(&csv, "id\n1\n").unwrap();
        assert_eq!(read(path, &CsvOptions::default()).unwrap().crs_epsg(), None);
    }

    /// The records of `data`, one byte at a time: the reference of [`Records::next_record`].
    fn records_by_byte(data: &[u8], sep: u8) -> Vec<Vec<Vec<u8>>> {
        let (mut i, mut records) = (0, Vec::new());
        while i < data.len() {
            let (mut fields, mut field, mut quoted) = (Vec::new(), Vec::new(), false);
            while i < data.len() {
                let b = data[i];
                i += 1;
                if quoted {
                    if b != b'"' {
                        field.push(b);
                    } else if data.get(i) == Some(&b'"') {
                        field.push(b'"');
                        i += 1;
                    } else {
                        quoted = false;
                    }
                } else if b == b'"' && field.iter().all(u8::is_ascii_whitespace) {
                    field.clear();
                    quoted = true;
                } else if b == sep {
                    fields.push(std::mem::take(&mut field));
                } else if b == b'\n' || b == b'\r' {
                    if b == b'\r' && data.get(i) == Some(&b'\n') {
                        i += 1;
                    }
                    break;
                } else {
                    field.push(b);
                }
            }
            fields.push(field);
            records.push(fields);
        }
        records
    }

    /// Records are cut as a byte-by-byte reading cuts them, whatever the buffer's size.
    #[test]
    fn records_match_a_byte_by_byte_reading() {
        let alphabet = *b"ab ,;\t\"\"\n\r\n\xc3\xa9";
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        for round in 0..4000 {
            let len = round % 48;
            let data: Vec<u8> = (0..len)
                .map(|_| {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    alphabet[(seed >> 33) as usize % alphabet.len()]
                })
                .collect();
            for sep in *b",\t\n\r\"" {
                let expected = records_by_byte(&data, sep);
                for buffer in [1, 2, 3, 5, 64] {
                    let mut rows = Records::new(&data[..], sep);
                    rows.buf = vec![0; buffer];
                    let mut got = Vec::new();
                    while let Some(r) = rows.next_record().unwrap() {
                        got.push(r);
                    }
                    assert_eq!(got, expected, "{:?}, separator {:?}, buffer {buffer}", String::from_utf8_lossy(&data), sep as char);
                }
            }
        }
    }

    /// Merging the types two parts of a column's values give is adding the values in order.
    #[test]
    fn merged_type_inference_is_sequential() {
        let values = ["", "1", "1.5", "2020-01-01", "2020-01-01 10:00:00", "x"];
        let mut sequences: Vec<Vec<&str>> = vec![vec![]];
        for _ in 0..4 {
            let longer: Vec<_> = sequences.iter().flat_map(|s| values.iter().map(move |v| [s.clone(), vec![*v]].concat())).collect();
            sequences.extend(longer);
        }
        let infer = |values: &[&str]| {
            let mut t = TypeInference::default();
            values.iter().for_each(|v| t.add(v));
            t
        };
        for all in &sequences {
            for cut in 0..=all.len() {
                let mut merged = infer(&all[..cut]);
                merged.merge(&infer(&all[cut..]));
                assert_eq!(merged.field_type(), infer(all).field_type(), "{all:?} cut at {cut}");
            }
        }
    }

    /// Merging the SRIDs two parts of a column's geometries give is adding them in order.
    #[test]
    fn merged_srid_scan_is_sequential() {
        let prefixes = [SridPrefix::Absent, SridPrefix::Srid(4326), SridPrefix::Srid(3857), SridPrefix::Malformed];
        let mut sequences: Vec<Vec<SridPrefix>> = vec![vec![]];
        for _ in 0..4 {
            let longer: Vec<_> = sequences.iter().flat_map(|s| prefixes.iter().map(move |p| [s.clone(), vec![*p]].concat())).collect();
            sequences.extend(longer);
        }
        let scan = |prefixes: &[SridPrefix]| prefixes.iter().fold(SridScan::Unseen, |s, p| s.add(*p));
        for all in &sequences {
            for cut in 0..=all.len() {
                assert_eq!(scan(&all[..cut]).merge(scan(&all[cut..])), scan(all), "{all:?} cut at {cut}");
            }
        }
    }

    /// The first pass hands rows to the threads in batches, but what a row far into the file holds
    /// still decides the layer: a value that contradicts the type, a coordinate outside longitudes
    /// and latitudes, a different SRID, a byte that is not UTF-8. The layer is as the whole text
    /// read in order gives it.
    #[test]
    fn a_late_row_decides_the_layer_as_in_a_serial_read() {
        let rows = 3 * SCAN_BATCH + 5;
        let dir = tempfile::tempdir().unwrap();
        let read_file = |name: &str, bytes: &[u8]| {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            let mut stream = CsvStream::open(path.to_str().unwrap(), &CsvOptions::default()).unwrap();
            let mut layer = stream.layer.clone();
            while let Some(features) = stream.next_rows(100_000).unwrap() {
                layer.features.extend(features);
            }
            layer
        };
        let types = |l: &Layer| l.schema.fields().iter().map(|f| f.field_type).collect::<Vec<_>>();
        let build = |header: &str, row: &dyn Fn(usize) -> String, last: &str| {
            let mut text = format!("{header}\n");
            (0..rows).for_each(|i| text.push_str(&format!("{}\n", row(i))));
            text.push_str(last);
            text.push('\n');
            text
        };
        let check = |name: &str, text: &str| {
            let streamed = read_file(name, text.as_bytes());
            let serial = parse(text, name, &CsvOptions::default()).unwrap();
            assert_eq!(
                streamed.schema.fields().iter().map(|f| (&f.name, f.field_type)).collect::<Vec<_>>(),
                serial.schema.fields().iter().map(|f| (&f.name, f.field_type)).collect::<Vec<_>>(),
                "{name}"
            );
            assert_eq!(streamed.crs_epsg(), serial.crs_epsg(), "{name}");
            assert_eq!(format!("{:?}", streamed.features), format!("{:?}", serial.features), "{name}");
            streamed
        };

        let text = build("id,when,note", &|i| format!("{i},2024-01-02,n{i}"), "x,2024-01-02 10:00:00,last");
        let layer = check("late_text.csv", &text);
        assert_eq!(types(&layer), [FieldType::Text, FieldType::DateTime, FieldType::Text]);
        assert_eq!(layer.features[0].attributes[0], FieldValue::Text("0".into()));

        let text = build("id,value", &|i| format!("{i},{i}"), "1,2.5");
        assert_eq!(types(&check("late_real.csv", &text)), [FieldType::Integer, FieldType::Float]);

        let text = build("lon,lat", &|i| format!("{},{}", i % 90, i % 45), "200,10");
        assert_eq!(check("late_projected.csv", &text).crs_epsg(), None);
        let text = build("lon,lat", &|i| format!("{},{}", i % 90, i % 45), "90,45");
        assert_eq!(check("lonlat.csv", &text).crs_epsg(), Some(4326));

        let text = build("WKT,id", &|i| format!("\"POINT ({} {})\",{i}", i % 90, i % 45), "\"POINT (5000 10)\",last");
        assert_eq!(check("late_wkt.csv", &text).crs_epsg(), None);
        let text = build("WKT,id", &|i| format!("\"SRID=4326;POINT ({} {})\",{i}", i % 90, i % 45), "\"SRID=3857;POINT (1 2)\",last");
        assert_eq!(check("late_srid.csv", &text).crs_epsg(), None);
        let text = build("WKT,id", &|i| format!("\"SRID=4326;POINT ({} {})\",{i}", i % 90, i % 45), "\"SRID=4326;POINT (1 2)\",last");
        assert_eq!(check("same_srid.csv", &text).crs_epsg(), Some(4326));

        let mut bytes = build("id,name", &|i| format!("{i},plain"), "").into_bytes();
        bytes.pop();
        bytes.extend_from_slice(b"1,caf\xe9\n");
        let layer = read_file("late_latin1.csv", &bytes);
        assert_eq!(layer.features.last().unwrap().attributes[1], FieldValue::Text("caf\u{e9}".into()));
    }
}
