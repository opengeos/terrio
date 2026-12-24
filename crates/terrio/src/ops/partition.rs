// SPDX-FileCopyrightText: Copyright (c) 2025, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Derived from (translated to Rust and modified):
//   GDAL v3.13.3:
//     apps/gdalalg_vector_partition.cpp

//! Partitioning a vector dataset into files by field values, as `gdal vector partition` does:
//! Hive-style directories (`field=value/part_0000000001.ext`) or flat file names
//! (`{LAYER_NAME}_{FIELD_VALUE}_0000000001.ext`), with parts limited in feature count or
//! estimated file size.

use crate::formats::VectorDriver;
use crate::ops::vector_schema::{OgrFieldType, OgrType, ogr_type};
use crate::vector::{Feature, FieldType, FieldValue, Geometry, Layer};
use crate::{Error, Result};

#[cfg(fs)]
mod held;

/// The value Hive partitioning gives null values.
pub const NULL_MARKER: &str = "__HIVE_DEFAULT_PARTITION__";

/// The smallest size a part file is estimated to have, as GDAL estimates it.
const MIN_FILE_SIZE: u64 = 65536;

/// How partitions are laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PartitionScheme {
    /// Nested `field=value` directories under a directory per layer.
    #[default]
    Hive,
    /// Files directly in the output directory, named from the layer name and field values.
    Flat,
}

impl PartitionScheme {
    /// Parses `hive` or `flat`.
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "hive" => Self::Hive,
            "flat" => Self::Flat,
            _ => return Err(Error::InvalidArgument(format!("unknown partitioning scheme '{s}': expected hive or flat"))),
        })
    }
}

/// Options of [`partition`].
#[derive(Debug, Clone, Default)]
pub struct PartitionOptions {
    /// The fields to partition on, in directory order: String or Integer fields, or
    /// `OGR_GEOMETRY` for the geometry type. May be empty when a limit is given.
    pub fields: Vec<String>,
    /// The layout.
    pub scheme: PartitionScheme,
    /// The file name pattern, with `{LAYER_NAME}`, `{FIELD_VALUE}` and one `%d`, `%5d` or
    /// `%05d` part number (`part_%010d` for Hive, `{LAYER_NAME}_{FIELD_VALUE}_%010d` flat).
    pub pattern: Option<String>,
    /// The most features per part.
    pub feature_limit: Option<usize>,
    /// The largest estimated size of a part, in bytes (at least 1 MiB).
    pub max_file_size: Option<u64>,
    /// Leave the partitioning fields out of the parts (automatic for Hive GeoParquet).
    pub omit_partitioned_fields: bool,
}

/// One part: its path (relative to the output directory, `/`-separated, with the extension)
/// and its features.
#[derive(Debug, Clone)]
pub struct Partition {
    /// The relative path.
    pub path: String,
    /// The layer to write.
    pub layer: Layer,
}

/// Percent-encodes a name as GDAL encodes partition keys and file names: bytes outside `!` to
/// DEL, and `:`, `/`, `\`, `>`, `%`, `=`.
pub fn percent_encode(s: &str) -> String {
    if matches!(s, "." | "..") {
        return "%2E".repeat(s.len());
    }
    let mut out = String::with_capacity(s.len());
    for &c in s.as_bytes() {
        if c > 32 && c <= 127 && !matches!(c, b':' | b'/' | b'\\' | b'>' | b'%' | b'=') {
            out.push(c as char);
        } else {
            out.push_str(&format!("%{c:02X}"));
        }
    }
    out
}

/// A parsed file name pattern: the text before and after the part number, its digit count and
/// whether it pads with zeros.
struct Pattern {
    prefix: String,
    suffix: String,
    digits: usize,
    zeros: bool,
}

fn parse_pattern(p: &str) -> Result<Pattern> {
    // Part files stay in the output directory (or their partition's).
    if p.contains(['/', '\\']) || p.contains("..") {
        return Err(Error::InvalidArgument(format!("pattern '{p}': path separators and '..' are not allowed")));
    }
    let at = p.find('%').ok_or_else(|| Error::InvalidArgument("missing '%' character in pattern".into()))?;
    if p[at + 1..].contains('%') {
        return Err(Error::InvalidArgument("a single '%' character is expected in pattern".into()));
    }
    let spec: String = p[at + 1..].chars().take_while(char::is_ascii_digit).collect();
    if !p[at + 1 + spec.len()..].starts_with('d') {
        return Err(Error::InvalidArgument("pattern value must include a single '%[0]?[1-9]?[0]?d' part number specification".into()));
    }
    let digits = spec.parse::<usize>().unwrap_or(0);
    if digits > 10 {
        return Err(Error::InvalidArgument("number of digits in part number specification should be in [1,10] range".into()));
    }
    Ok(Pattern { prefix: p[..at].to_string(), suffix: p[at + 2 + spec.len()..].to_string(), digits, zeros: spec.starts_with('0') })
}

impl Pattern {
    fn name(&self, counter: usize) -> String {
        let n = counter.to_string();
        let pad = if self.zeros { '0' } else { ' ' };
        let fill: String = std::iter::repeat_n(pad, self.digits.saturating_sub(n.len())).collect();
        format!("{}{fill}{n}{}", self.prefix, self.suffix)
    }
}

/// The file extension GDAL gives a format's files (its first extension).
pub fn driver_extension(d: VectorDriver) -> &'static str {
    match d {
        VectorDriver::GeoJSON => "json",
        VectorDriver::MapInfo => "tab",
        _ => d.info().extensions.first().copied().unwrap_or("dat"),
    }
}

/// The size of a geometry's WKB encoding.
fn wkb_size(g: &Geometry) -> u64 {
    use crate::vector::{Curve, CurveSegment, Surface};
    let (z, m) = crate::vector::geometry_dims(g);
    let coord = 16 + 8 * (u64::from(z) + u64::from(m));
    let ring = |n: usize| 4 + n as u64 * coord;
    let seg_size = |s: &CurveSegment| 9 + s.coords().len() as u64 * coord;
    let curve_size = |c: &Curve| match c {
        Curve::LineString(cs) | Curve::CircularString(cs) => 9 + cs.len() as u64 * coord,
        Curve::CompoundCurve(segs) => 9 + segs.iter().map(seg_size).sum::<u64>(),
    };
    match g {
        Geometry::Point(_) => 5 + coord,
        Geometry::LineString(cs) | Geometry::CircularString(cs) => 9 + cs.len() as u64 * coord,
        Geometry::MultiPoint(cs) => 9 + cs.len() as u64 * (5 + coord),
        Geometry::Polygon { exterior, interiors } => 9 + ring(exterior.0.len()) + interiors.iter().map(|r| ring(r.0.len())).sum::<u64>(),
        Geometry::MultiLineString(ls) => 9 + ls.iter().map(|l| 9 + l.len() as u64 * coord).sum::<u64>(),
        Geometry::MultiPolygon(ps) => {
            9 + ps.iter().map(|(e, h)| 9 + ring(e.0.len()) + h.iter().map(|r| ring(r.0.len())).sum::<u64>()).sum::<u64>()
        }
        Geometry::GeometryCollection(gs) => 9 + gs.iter().map(wkb_size).sum::<u64>(),
        Geometry::CompoundCurve(segs) => 9 + segs.iter().map(seg_size).sum::<u64>(),
        Geometry::CurvePolygon { exterior, interiors } => 9 + curve_size(exterior) + interiors.iter().map(curve_size).sum::<u64>(),
        Geometry::MultiCurve(cs) => 9 + cs.iter().map(curve_size).sum::<u64>(),
        Geometry::MultiSurface(ss) => {
            9 + ss
                .iter()
                .map(|s| match s {
                    Surface::Polygon { exterior, interiors } => {
                        9 + ring(exterior.0.len()) + interiors.iter().map(|r| ring(r.0.len())).sum::<u64>()
                    }
                    Surface::CurvePolygon { exterior, interiors } => {
                        9 + curve_size(exterior) + interiors.iter().map(curve_size).sum::<u64>()
                    }
                })
                .sum::<u64>()
        }
    }
}

/// GDAL's estimate of the bytes a feature adds to a file (binary formats store numbers in their
/// size, text formats in their decimal length).
fn feature_size(layer: &Layer, f: &Feature, omitted: &[bool], wide: &[bool], binary: bool) -> u64 {
    let fields = layer.schema.fields();
    let mut n = 16 + 4 * fields.len() as u64;
    for (i, def) in fields.iter().enumerate() {
        if omitted.get(i).copied().unwrap_or(false) {
            continue;
        }
        let v = f.attributes.get(i);
        n += match def.field_type {
            FieldType::Integer | FieldType::Boolean => match (wide[i], binary) {
                (false, true) => 4,
                (false, false) => 11,
                (true, true) => 8,
                (true, false) => 21,
            },
            FieldType::Float => {
                if binary {
                    8
                } else {
                    15
                }
            }
            FieldType::Text | FieldType::Json => 4 + v.and_then(FieldValue::as_str).map_or(0, |s| s.len() as u64),
            FieldType::Blob => 4 + v.and_then(FieldValue::as_blob).map_or(0, |b| b.len() as u64),
            FieldType::Date => 4 + 11,
            FieldType::DateTime => 4 + 30,
        };
    }
    n += 4;
    if let Some(g) = &f.geometry {
        n += wkb_size(g);
    }
    n
}

/// GDAL's name of a geometry's type, as a partition key (`POINT`, `MULTIPOLYGONZ`).
fn geometry_key(g: &Geometry) -> String {
    let (z, m) = crate::vector::geometry_dims(g);
    format!("{}{}{}", g.geom_type().as_str().to_ascii_uppercase(), if z { "Z" } else { "" }, if m { "M" } else { "" })
}

/// One partitioning field: its index (`None` for the geometry) and encoded name.
struct Key {
    index: Option<usize>,
    name: String,
}

/// The options of a partitioning, checked and completed for an output format.
struct Rules<'a> {
    o: &'a PartitionOptions,
    omit: bool,
    /// Whether the format stores numbers in their size.
    binary: bool,
    /// GDAL's estimate of the spatial index: bytes per feature, and what its depth multiplies.
    index: (u64, u64),
    extension: &'static str,
    pattern: String,
}

impl<'a> Rules<'a> {
    fn new(o: &'a PartitionOptions, driver: VectorDriver) -> Result<Self> {
        if o.fields.is_empty() && o.feature_limit.is_none() && o.max_file_size.is_none() {
            return Err(Error::InvalidArgument("when no field is given, a feature limit and/or a maximum file size must be".into()));
        }
        if o.feature_limit == Some(0) {
            return Err(Error::InvalidArgument("the feature limit must be positive".into()));
        }
        if let Some(s) = o.max_file_size
            && s < 1024 * 1024
        {
            return Err(Error::InvalidArgument("the maximum file size should be at least one MB".into()));
        }
        let default_pattern = match (o.scheme, o.fields.is_empty()) {
            (PartitionScheme::Hive, _) => "part_%010d",
            (PartitionScheme::Flat, true) => "{LAYER_NAME}_%010d",
            (PartitionScheme::Flat, false) => "{LAYER_NAME}_{FIELD_VALUE}_%010d",
        };
        let pattern = o.pattern.clone().unwrap_or_else(|| default_pattern.to_string());
        parse_pattern(&pattern)?;
        Ok(Self {
            o,
            omit: o.omit_partitioned_fields || (driver == VectorDriver::Parquet && o.scheme == PartitionScheme::Hive),
            binary: matches!(driver, VectorDriver::Parquet | VectorDriver::GPKG | VectorDriver::FlatGeobuf),
            index: match driver {
                VectorDriver::GPKG => (36, 1),
                VectorDriver::FlatGeobuf => (1, 40),
                _ => (0, 0),
            },
            extension: driver_extension(driver),
            pattern,
        })
    }
}

/// The features of a layer that share the values of the partitioning fields.
struct Group {
    dir: String,
    pattern: Pattern,
    /// The layer of its parts, without features.
    template: Layer,
    /// The numbers of its parts among all of them, and the features and estimated size of the last.
    parts: Vec<usize>,
    count: usize,
    size: u64,
}

/// Tells the part of each feature of a layer.
struct Splitter<'a> {
    rules: &'a Rules<'a>,
    /// The layer, without features.
    layer: Layer,
    keys: Vec<Key>,
    /// Whether each field is a 64-bit integer field, for the size estimates.
    wide: Vec<bool>,
    omitted: Vec<bool>,
    /// In the order their first features came.
    groups: Vec<Group>,
    by_key: std::collections::HashMap<String, usize>,
}

impl<'a> Splitter<'a> {
    /// `types` are those of the fields of `layer`, whose features are not looked at.
    fn new(rules: &'a Rules<'a>, layer: &Layer, types: &[OgrType]) -> Result<Self> {
        let fields = layer.schema.fields();
        let mut keys = Vec::new();
        for name in &rules.o.fields {
            match layer.schema.field_index(name).or_else(|| fields.iter().position(|f| f.name.eq_ignore_ascii_case(name))) {
                Some(i) => {
                    if !matches!(fields[i].field_type, FieldType::Text | FieldType::Integer | FieldType::Boolean) {
                        return Err(Error::Unsupported(format!(
                            "field '{name}' not valid for partitioning: only fields of type String, Integer or Integer64, or geometry fields, are accepted"
                        )));
                    }
                    keys.push(Key { index: Some(i), name: percent_encode(name) });
                }
                None if name == "OGR_GEOMETRY" => keys.push(Key { index: None, name: "OGR_GEOMETRY".into() }),
                None => return Err(Error::InvalidArgument(format!("cannot find field '{name}' in layer '{}'", layer.name))),
            }
        }
        let omitted = (0..fields.len()).map(|i| rules.omit && keys.iter().any(|k| k.index == Some(i))).collect();
        let mut schema = Layer::new(layer.name.clone());
        schema.geom_type = layer.geom_type;
        schema.crs = layer.crs.clone();
        schema.schema = layer.schema.clone();
        let wide = types.iter().map(|t| t.field_type == OgrFieldType::Integer64).collect();
        Ok(Self { rules, layer: schema, keys, wide, omitted, groups: Vec::new(), by_key: Default::default() })
    }

    fn key(&self, f: &Feature) -> String {
        let value = |k: &Key| match k.index {
            None => f.geometry.as_ref().map_or_else(|| NULL_MARKER.to_string(), geometry_key),
            Some(i) => match f.attributes.get(i) {
                Some(FieldValue::Text(s)) => percent_encode(s),
                Some(FieldValue::Integer(v)) => v.to_string(),
                Some(FieldValue::Boolean(b)) => u8::from(*b).to_string(),
                _ => NULL_MARKER.to_string(),
            },
        };
        self.keys.iter().map(|k| format!("{}={}", k.name, value(k))).collect::<Vec<_>>().join("/")
    }

    /// The group of the features of a key, `first` being the first of them.
    fn group(&self, key: &str, first: &Feature) -> Result<Group> {
        let layer = &self.layer;
        let layer_dir = if layer.name.is_empty() { "%00".to_string() } else { percent_encode(&layer.name) };
        let field_value = key
            .split('/')
            .map(|t| match t.split_once('=') {
                Some((_, v)) if v == NULL_MARKER => "__NULL__".to_string(),
                Some((_, v)) if !v.is_empty() => v.to_string(),
                _ => "__EMPTY__".to_string(),
            })
            .collect::<Vec<_>>()
            .join("_");
        let substitute = |s: &str| crate::ops::concat::fill_template(s, &[("LAYER_NAME", &layer_dir), ("FIELD_VALUE", &field_value)]);
        let pattern = parse_pattern(&self.rules.pattern)?;
        let pattern = Pattern { prefix: substitute(&pattern.prefix), suffix: substitute(&pattern.suffix), ..pattern };
        let dir = match self.rules.o.scheme {
            PartitionScheme::Hive if key.is_empty() => layer_dir.clone(),
            PartitionScheme::Hive => format!("{layer_dir}/{key}"),
            PartitionScheme::Flat => String::new(),
        };
        // Without the partitioned fields when omitted, with the geometry type when partitioning on it.
        let mut template = Layer::new(layer.name.clone());
        template.geom_type = layer.geom_type;
        template.crs = layer.crs.clone();
        for (d, _) in layer.schema.fields().iter().zip(&self.omitted).filter(|(_, omitted)| !**omitted) {
            template.add_field(d.clone());
        }
        if self.keys.iter().any(|k| k.index.is_none()) {
            template.geom_type = first.geometry.as_ref().map(|g| g.geom_type());
        }
        Ok(Group { dir, pattern, template, parts: Vec::new(), count: 0, size: 0 })
    }

    /// The part of the next feature: one of those given before, or `new` for the first of a part.
    fn part(&mut self, f: &Feature, new: usize) -> Result<usize> {
        let key = self.key(f);
        let g = match self.by_key.get(&key) {
            Some(&g) => g,
            None => {
                self.groups.push(self.group(&key, f)?);
                self.by_key.insert(key, self.groups.len() - 1);
                self.groups.len() - 1
            }
        };
        let (o, (per_feature, per_log2)) = (self.rules.o, self.rules.index);
        let group = &mut self.groups[g];
        let count = group.count as u64;
        let index = if f.geometry.is_some() && per_feature > 0 && count > 0 {
            (count * per_feature + (count as f64).log2().ceil() as u64) * per_log2
        } else {
            0
        };
        let full = o.feature_limit.is_some_and(|l| group.count >= l) || o.max_file_size.is_some_and(|m| group.size + index >= m);
        if group.parts.is_empty() || (full && count > 0) {
            group.parts.push(new);
            group.count = 0;
            group.size = MIN_FILE_SIZE;
        }
        if o.max_file_size.is_some() {
            group.size += feature_size(&self.layer, f, &self.omitted, &self.wide, self.rules.binary);
        }
        group.count += 1;
        Ok(group.parts[group.parts.len() - 1])
    }

    /// A feature as its part holds it.
    fn written<'f>(&self, f: &'f Feature) -> std::borrow::Cow<'f, Feature> {
        if !self.omitted.contains(&true) {
            return std::borrow::Cow::Borrowed(f);
        }
        let kept = f.attributes.iter().zip(&self.omitted).filter(|(_, omitted)| !**omitted).map(|(v, _)| v.clone()).collect();
        std::borrow::Cow::Owned(Feature { fid: f.fid, geometry: f.geometry.clone(), attributes: kept })
    }
}

/// The number the features of each part were given ([`Splitter::part`]), its path and its layer,
/// without features: group by group, in the order the groups came.
fn parts_of<'s>(splitters: &'s [Splitter]) -> Result<Vec<(usize, String, &'s Layer)>> {
    let mut out = Vec::new();
    for s in splitters {
        for g in &s.groups {
            for (n, &part) in g.parts.iter().enumerate() {
                let file = format!("{}.{}", g.pattern.name(n + 1), s.rules.extension);
                let path = if g.dir.is_empty() { file } else { format!("{}/{file}", g.dir) };
                out.push((part, path, &g.template));
            }
        }
    }
    // Two parts of one path would be written into one file.
    let mut seen = std::collections::HashSet::new();
    if let Some((_, path, _)) = out.iter().find(|p| !seen.insert(p.1.as_str())) {
        return Err(Error::InvalidArgument(format!(
            "several partitions would be written to '{path}': give a pattern with {{FIELD_VALUE}} (and {{LAYER_NAME}})"
        )));
    }
    Ok(out)
}

fn types_of(layer: &Layer) -> Vec<OgrType> {
    (0..layer.schema.len()).map(|i| ogr_type(layer, i)).collect()
}

/// Partitions layers as `gdal vector partition` does, returning the parts to write with the
/// extension `extension`: features grouped by the values of the partitioning fields (in the
/// order they first appear), each group split into parts of at most `feature_limit` features
/// and `max_file_size` estimated bytes (`binary` tells how the format stores numbers), parts
/// numbered from 1. `driver` is the output format, for its size estimates and the automatic
/// omission of Hive-partitioned fields in GeoParquet.
pub fn partition(layers: &[Layer], o: &PartitionOptions, driver: VectorDriver) -> Result<Vec<Partition>> {
    let rules = Rules::new(o, driver)?;
    let mut splitters = Vec::new();
    let mut features: Vec<Vec<Feature>> = Vec::new();
    for layer in layers {
        let mut splitter = Splitter::new(&rules, layer, &types_of(layer))?;
        for f in &layer.features {
            let part = splitter.part(f, features.len())?;
            if part == features.len() {
                features.push(Vec::new());
            }
            features[part].push(splitter.written(f).into_owned());
        }
        splitters.push(splitter);
    }
    let with_features = |(part, path, template): (usize, String, &Layer)| {
        let mut layer = template.clone();
        layer.features = std::mem::take(&mut features[part]);
        Partition { path, layer }
    };
    Ok(parts_of(&splitters)?.into_iter().map(with_features).collect())
}

/// Refuses overwriting a partition directory that contains the input dataset.
/// Call before partitioning a path source; in-memory sources have no path to protect.
pub fn check_input_directory(input: &str, output: &str) -> Result<()> {
    if std::fs::canonicalize(input).ok().zip(std::fs::canonicalize(output).ok()).is_some_and(|(input, output)| input.starts_with(output)) {
        return Err(Error::InvalidArgument("partition output directory contains the input dataset".into()));
    }
    Ok(())
}

/// What to do with an existing output directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PartitionWriteMode {
    /// Fail when it exists.
    #[default]
    Create,
    /// Remove it first, when it looks like the output of a partitioning.
    Overwrite,
    /// Keep the parts it has, numbering new parts after them.
    Append,
}

/// Partitions layers into files under `dir` (see [`partition`]), written with `options` (whose
/// driver is the output format), and returns the paths written. An existing `dir` is refused,
/// replaced (`Overwrite`, only when it looks like the output of a partitioning: Hive
/// `layer/field=value` directories, or flat files only) or added to (`Append`: new parts are
/// numbered after the existing ones; GDAL also fills the last existing part while it has
/// room). The input layers are materialized: callers must ensure source files are not
/// inside an overwrite target; path-based callers can use [`check_input_directory`]. The parts are
/// sorted in a temporary file beyond 4 MiB for one part or 16 MiB in all.
#[cfg(fs)]
pub fn partition_to_dir(
    layers: &[Layer],
    dir: &str,
    o: &PartitionOptions,
    options: &crate::VectorWriteOptions,
    mode: PartitionWriteMode,
) -> Result<Vec<String>> {
    let rules = Rules::new(o, output_driver(dir, options)?)?;
    let mut sorted = Sorted::default();
    for layer in layers {
        let mut splitter = Splitter::new(&rules, layer, &types_of(layer))?;
        sorted.add(&mut splitter, &layer.features)?;
        sorted.splitters.push(splitter);
    }
    sorted.write(dir, o.scheme, options, mode, STREAM_OVER)
}

/// [`partition_to_dir`] of the layers of the dataset `src` that `open` selects, read a chunk of
/// features at a time and set aside in a temporary file ([`crate::config`] tells where) beyond
/// 4 MiB for one part or 16 MiB in all. The input is read to its end before `dir` is changed, and
/// `Overwrite` refuses a `dir` that contains `src`. When `options.driver` is `None`, the output
/// format is inferred from `src` if that format can write and stream. `None`, with nothing
/// written, when the formats do not stream (see [`crate::stream::can_convert_stream`]) or when an
/// inferred format differs from the dataset actually opened.
#[cfg(fs)]
pub fn partition_file_to_dir(
    src: &str,
    open: &crate::VectorOpenOptions,
    dir: &str,
    o: &PartitionOptions,
    options: &crate::VectorWriteOptions,
    mode: PartitionWriteMode,
) -> Result<Option<Vec<String>>> {
    use crate::ops::vector_schema::{has_past_int32, reader_types};
    use crate::stream::{self, DEFAULT_CHUNK};
    if mode == PartitionWriteMode::Overwrite {
        check_input_directory(src, dir)?;
    }
    let inferred = options.driver.is_none();
    let mut options = options.clone();
    if inferred {
        let writes = |d: &VectorDriver| d.info().write && !d.info().extensions.is_empty();
        let Some(driver) = VectorDriver::for_extension(src).filter(writes) else {
            return Ok(None);
        };
        options.driver = Some(driver);
    }
    let driver = output_driver(dir, &options)?;
    let rules = Rules::new(o, driver)?;
    crate::formats::check_allowed(src, Some(crate::formats::Kind::Vector))?;
    let convert = stream::ConvertOptions { open: open.clone(), write: options.clone(), ..Default::default() };
    if VectorDriver::for_extension(src) == Some(VectorDriver::OSM) || !stream::can_convert_stream(src, dir, &convert) {
        return Ok(None);
    }
    let readers = stream::open_layers(src, open, DEFAULT_CHUNK)?;
    // A `.geojson` file can hold CityJSON: when inferring the output format, fall back to the
    // whole-dataset path if the opened dataset's actual driver differs from the guessed one.
    if inferred && readers.iter().any(|r| r.driver().is_some_and(|d| d != driver)) {
        return Ok(None);
    }
    let mut sorted = Sorted::default();
    for (n, mut reader) in readers.into_iter().enumerate() {
        let mut types = reader_types(&reader);
        // The estimated size of an integer depends on all the values of its field.
        if o.max_file_size.is_some() && types.contains(&OgrType::new(OgrFieldType::Integer)) {
            let mut first = match reader.reopen() {
                Some(first) => first?,
                None => stream::open_layers(src, open, DEFAULT_CHUNK)?
                    .into_iter()
                    .nth(n)
                    .ok_or_else(|| Error::InvalidData(format!("'{src}' changed while it was read")))?,
            };
            while let Some(chunk) = first.read_chunk(DEFAULT_CHUNK)? {
                for (i, t) in types.iter_mut().enumerate().filter(|(_, t)| **t == OgrType::new(OgrFieldType::Integer)) {
                    if has_past_int32(&chunk.features, &[i]) {
                        *t = OgrType::new(OgrFieldType::Integer64);
                    }
                }
            }
        }
        let mut splitter = Splitter::new(&rules, reader.layer(), &types)?;
        reader.set_chunk_bytes(stream::AHEAD_CHUNK_BYTES / 2);
        stream::write_ahead(|| reader.read_chunk(DEFAULT_CHUNK), |chunk| sorted.add(&mut splitter, &chunk.features))?;
        sorted.splitters.push(splitter);
    }
    sorted.write(dir, o.scheme, &options, mode, STREAM_OVER).map(Some)
}

#[cfg(fs)]
fn output_driver(dir: &str, options: &crate::VectorWriteOptions) -> Result<VectorDriver> {
    crate::dataset::ensure_local_output(dir)?;
    let driver = options.driver.ok_or_else(|| Error::InvalidArgument("partitioning needs an output format".into()))?;
    driver.ensure_built()?;
    if !driver.info().write {
        return Err(Error::Unsupported(format!("the {} driver cannot write", driver.name())));
    }
    Ok(driver)
}

/// The bytes of features beyond which a part is written as a stream.
#[cfg(fs)]
const STREAM_OVER: usize = 4 << 20;

/// The most parts written at once: each holds a few pieces of its features.
#[cfg(fs)]
const AT_ONCE: usize = 4;

/// The features of layers, by part.
#[cfg(fs)]
#[derive(Default)]
struct Sorted<'a> {
    splitters: Vec<Splitter<'a>>,
    held: held::Held,
    parts: usize,
}

#[cfg(fs)]
impl<'a> Sorted<'a> {
    fn add(&mut self, splitter: &mut Splitter<'a>, features: &[Feature]) -> Result<()> {
        for f in features {
            let part = splitter.part(f, self.parts)?;
            self.parts = self.parts.max(part + 1);
            self.held.push(part, &splitter.written(f))?;
        }
        Ok(())
    }

    /// Writes the parts under `dir`, those of more than `stream_over` bytes as streams.
    fn write(
        self,
        dir: &str,
        scheme: PartitionScheme,
        options: &crate::VectorWriteOptions,
        mode: PartitionWriteMode,
        stream_over: usize,
    ) -> Result<Vec<String>> {
        use std::path::Path;
        let parts = parts_of(&self.splitters)?;
        let driver = output_driver(dir, options)?;
        let root = Path::new(dir);
        let new_root = !root.exists();
        let marker = root.join(".terrio-partition");
        let signature = format!("terrio partition {scheme:?} {driver:?}\n");
        if root.exists() {
            match mode {
                PartitionWriteMode::Create => {
                    return Err(Error::InvalidArgument(format!("'{dir}' already exists: overwrite or append to it")));
                }
                PartitionWriteMode::Overwrite => {
                    if std::fs::read_to_string(&marker).ok().as_deref() != Some(signature.as_str())
                        || !looks_partitioned(root, scheme, driver)?
                    {
                        return Err(Error::InvalidArgument(format!(
                            "refusing to remove '{dir}': it does not look like a partitioned dataset; remove it yourself if you are sure"
                        )));
                    }
                    std::fs::remove_dir_all(root)?;
                }
                PartitionWriteMode::Append => {}
            }
        }
        // In append mode, part numbers continue those in the directory.
        // Names that differ only by case can refer to the same file or directory on
        // case-insensitive filesystems: resolve append targets and write in turn so each group
        // sees earlier parts already written.
        let mut seen_dirs: std::collections::HashMap<String, &str> = Default::default();
        let mut seen_paths: std::collections::HashMap<String, &str> = Default::default();
        let case_collision = parts.iter().any(|(_, rel, _)| {
            let dir = Path::new(rel).parent().and_then(Path::to_str).unwrap_or("");
            let dir_clash = *seen_dirs.entry(dir.to_lowercase()).or_insert(dir) != dir;
            let path_clash = *seen_paths.entry(rel.to_lowercase()).or_insert(rel.as_str()) != rel.as_str();
            dir_clash || path_clash
        });
        let mut appended_keys: std::collections::HashMap<String, usize> = Default::default();
        let mut paths = Vec::with_capacity(parts.len());
        if case_collision {
            for (part, rel, template) in parts {
                let mut path = root.join(rel);
                if mode == PartitionWriteMode::Append {
                    path = append_target(&path, &mut appended_keys);
                }
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let s = path.to_string_lossy().into_owned();
                write_part(&self.held, part, template, &s, driver, options, stream_over)?;
                paths.push(s);
            }
        } else {
            for (_, path, _) in &parts {
                let mut path = root.join(path);
                if mode == PartitionWriteMode::Append {
                    path = append_target(&path, &mut appended_keys);
                }
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                paths.push(path.to_string_lossy().into_owned());
            }
            let at_once = crate::par::threads().min(AT_ONCE);
            // The thread limit and the warnings are kept per thread.
            let limit = crate::par::scoped_thread_limit();
            let write = |i: usize| {
                let (part, _, template) = parts[i];
                let write = || write_part(&self.held, part, template, &paths[i], driver, options, stream_over);
                let (done, warnings) = crate::warnings::capture(|| match limit {
                    Some(limit) => crate::par::with_thread_limit(limit, write),
                    None => write(),
                });
                done.map(|()| warnings)
            };
            for warnings in crate::par::map_waiting(paths.len(), at_once, write)? {
                warnings.into_iter().for_each(crate::warnings::warn);
            }
        }
        if new_root || mode == PartitionWriteMode::Overwrite {
            std::fs::create_dir_all(root)?;
            std::fs::write(marker, signature)?;
        }
        Ok(paths)
    }
}

#[cfg(fs)]
fn write_part(
    held: &held::Held,
    part: usize,
    template: &Layer,
    path: &str,
    driver: VectorDriver,
    options: &crate::VectorWriteOptions,
    stream_over: usize,
) -> Result<()> {
    #[cfg(test)]
    crate::par::note_helper("TERRIO_TEST_PARTITION");
    use crate::ops::vector_filter::{WriteMode, write_vector_with_mode};
    use crate::stream;
    let with = |features: Vec<Feature>| {
        let mut layer = template.clone();
        layer.features = features;
        layer
    };
    // A file there (of a name that differs by its case, on some systems) is added to, by the layer
    // written whole. Hold the update lock across the existence check and streamed publication, as
    // `write_vector_with_mode` does, so concurrent appends cannot overwrite the same part.
    if held.size(part) > stream_over && stream::can_write_stream(driver) {
        let _lock = crate::update_lock::UpdateLock::beside(path)?;
        if !std::path::Path::new(path).exists() {
            let mut profile = None;
            if stream::profile_first(driver, template, options) {
                let mut at = 0;
                let profile = profile.insert(crate::drivers::vector::profile::LayerProfile::new(template));
                while let Some(features) = held.next(part, &mut at)? {
                    profile.add(&features);
                }
            }
            let mut at = 0;
            let next = || Ok(held.next(part, &mut at)?.map(with));
            if stream::write_layer(path, driver, template, profile.as_ref(), options, next)? {
                return Ok(());
            }
        }
    }
    let (mut at, mut features) = (0, Vec::new());
    while let Some(more) = held.next(part, &mut at)? {
        features.extend(more);
    }
    write_vector_with_mode(&[with(features)], path, options, WriteMode::Append)
}

/// Where a part goes when appending: numbered after the highest-numbered existing part of its
/// directory and name pattern.
#[cfg(fs)]
fn append_target(path: &std::path::Path, seen: &mut std::collections::HashMap<String, usize>) -> std::path::PathBuf {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else { return path.to_path_buf() };
    let (stem, ext) = name.rsplit_once('.').unwrap_or((name, ""));
    // The part number: the last run of digits (possibly padded with spaces).
    let Some(end) = stem.rfind(|c: char| c.is_ascii_digit()) else { return path.to_path_buf() };
    let start = stem[..=end].rfind(|c: char| !c.is_ascii_digit() && c != ' ').map_or(0, |i| i + 1);
    let (prefix, suffix) = (&stem[..start], &stem[end + 1..]);
    let width = end + 1 - start;
    let number: usize = stem[start..=end].trim().parse().unwrap_or(1);
    let key = format!("{}|{prefix}|{suffix}", dir.display());
    let (prefix_lo, suffix_lo) = (prefix.to_lowercase(), suffix.to_lowercase());
    let base = *seen.entry(key).or_insert_with(|| {
        std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .flatten()
                    .filter_map(|e| {
                        let n = e.file_name().to_string_lossy().into_owned();
                        let s = n.rsplit_once('.').map_or(n.as_str(), |(s, _)| s).to_lowercase();
                        s.strip_prefix(&prefix_lo).and_then(|r| r.strip_suffix(&suffix_lo)).and_then(|mid| mid.trim().parse::<usize>().ok())
                    })
                    .max()
                    .unwrap_or(0)
            })
            .unwrap_or(0)
    });
    let pad = if stem[start..=end].starts_with('0') { '0' } else { ' ' };
    let digits = (base + number).to_string();
    let fill: String = std::iter::repeat_n(pad, width.saturating_sub(digits.len())).collect();
    let dot = if ext.is_empty() { "" } else { "." };
    dir.join(format!("{prefix}{fill}{digits}{suffix}{dot}{ext}"))
}

/// Whether a directory looks like the output of a partitioning, as GDAL checks before
/// replacing it: empty, or (Hive) holding a `layer/field=value` directory, or (flat) no
/// directories.
#[cfg(fs)]
fn looks_partitioned(root: &std::path::Path, scheme: PartitionScheme, driver: VectorDriver) -> Result<bool> {
    fn directory(path: &std::path::Path, scheme: PartitionScheme, driver: VectorDriver, depth: usize) -> Result<bool> {
        if depth > 256 || std::fs::symlink_metadata(path)?.file_type().is_symlink() {
            return Ok(false);
        }
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if depth == 0 && entry.file_name() == ".terrio-partition" && kind.is_file() {
                continue;
            }
            if kind.is_dir() && scheme == PartitionScheme::Hive {
                // The first directory is the layer; subsequent ones are field=value.
                if (depth > 0 && !entry.file_name().to_string_lossy().contains('='))
                    || !directory(&entry.path(), scheme, driver, depth + 1)?
                {
                    return Ok(false);
                }
            } else if kind.is_file() && (scheme == PartitionScheme::Flat || depth >= 1) {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                // An append that was killed leaves the lock file of a part: accepted as that part is.
                let part = name.strip_suffix(crate::update_lock::SUFFIX).and_then(|n| n.strip_prefix('.')).unwrap_or(&name);
                let accepted = std::path::Path::new(part).extension().and_then(|ext| ext.to_str()).is_some_and(|ext| {
                    ext.eq_ignore_ascii_case(driver_extension(driver))
                        || (driver == VectorDriver::Shapefile
                            && ["shp", "shx", "dbf", "prj", "cpg"].iter().any(|e| ext.eq_ignore_ascii_case(e)))
                });
                if !accepted {
                    return Ok(false);
                }
            } else {
                return Ok(false);
            }
        }
        Ok(true)
    }
    directory(root, scheme, driver, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vector::FieldDef;

    fn layer() -> Layer {
        let mut l = Layer::new("my layer").with_epsg(4326);
        l.add_field(FieldDef::new("state", FieldType::Text));
        l.add_field(FieldDef::new("n", FieldType::Integer));
        for (i, s) in ["TN", "New York", "TN", "", "TN"].iter().enumerate() {
            let v = if s.is_empty() { FieldValue::Null } else { FieldValue::Text((*s).into()) };
            l.push(Feature {
                fid: i as u64,
                geometry: Some(Geometry::point(i as f64, 0.0)),
                attributes: vec![v, FieldValue::Integer(i as i64 % 2)],
            });
        }
        l
    }

    #[test]
    fn hive_partitions_with_limits() {
        let o = PartitionOptions { fields: vec!["state".into()], feature_limit: Some(2), ..Default::default() };
        let parts = partition(&[layer()], &o, VectorDriver::GPKG).unwrap();
        let paths: Vec<(&str, usize)> = parts.iter().map(|p| (p.path.as_str(), p.layer.len())).collect();
        assert_eq!(
            paths,
            [
                ("my%20layer/state=TN/part_0000000001.gpkg", 2),
                ("my%20layer/state=TN/part_0000000002.gpkg", 1),
                ("my%20layer/state=New%20York/part_0000000001.gpkg", 1),
                ("my%20layer/state=__HIVE_DEFAULT_PARTITION__/part_0000000001.gpkg", 1),
            ]
        );
        assert_eq!(parts[0].layer.schema.len(), 2);
    }

    #[test]
    fn flat_partitions_and_omitted_fields() {
        let o = PartitionOptions {
            fields: vec!["state".into(), "n".into()],
            scheme: PartitionScheme::Flat,
            omit_partitioned_fields: true,
            ..Default::default()
        };
        let parts = partition(&[layer()], &o, VectorDriver::GeoJSON).unwrap();
        assert_eq!(parts[0].path, "my%20layer_TN_0_0000000001.json");
        assert_eq!(parts[0].layer.len(), 3);
        assert_eq!(parts.last().unwrap().path, "my%20layer___NULL___1_0000000001.json");
        assert_eq!(parts[0].layer.schema.len(), 0);
        let o = PartitionOptions { pattern: Some("p%3d_{FIELD_VALUE}".into()), ..o };
        assert_eq!(partition(&[layer()], &o, VectorDriver::GeoJSON).unwrap()[0].path, "p  1_TN_0.json");
    }

    #[test]
    fn validates_options() {
        let base = PartitionOptions { fields: vec!["state".into()], ..Default::default() };
        assert!(partition(&[layer()], &PartitionOptions::default(), VectorDriver::GPKG).is_err());
        assert!(partition(&[layer()], &PartitionOptions { pattern: Some("part".into()), ..base.clone() }, VectorDriver::GPKG).is_err());
        assert!(partition(&[layer()], &PartitionOptions { max_file_size: Some(1000), ..base.clone() }, VectorDriver::GPKG).is_err());
        for bad in ["../x_%d", "a/b_%d", "a\\b_%d"] {
            assert!(
                partition(&[layer()], &PartitionOptions { pattern: Some(bad.into()), ..base.clone() }, VectorDriver::GPKG).is_err(),
                "{bad}"
            );
        }
        let flat = PartitionOptions { scheme: PartitionScheme::Flat, pattern: Some("part_%d".into()), ..base.clone() };
        assert!(partition(&[layer()], &flat, VectorDriver::GPKG).unwrap_err().to_string().contains("several partitions"));
        assert!(partition(&[layer()], &PartitionOptions { fields: vec!["missing".into()], ..base }, VectorDriver::GPKG).is_err());
        let parts = partition(&[layer()], &PartitionOptions { feature_limit: Some(4), ..Default::default() }, VectorDriver::GPKG).unwrap();
        assert_eq!(
            parts.iter().map(|p| p.path.as_str()).collect::<Vec<_>>(),
            ["my%20layer/part_0000000001.gpkg", "my%20layer/part_0000000002.gpkg"]
        );
    }

    #[test]
    fn partitions_by_geometry_type() {
        let mut l = layer();
        l.features[1].geometry = Some(Geometry::LineString(vec![crate::vector::Coord::xy(0.0, 0.0), crate::vector::Coord::xy(1.0, 1.0)]));
        let o = PartitionOptions { fields: vec!["OGR_GEOMETRY".into()], ..Default::default() };
        let parts = partition(&[l], &o, VectorDriver::GPKG).unwrap();
        assert_eq!(parts[1].path, "my%20layer/OGR_GEOMETRY=LINESTRING/part_0000000001.gpkg");
        assert_eq!(parts[1].layer.geom_type, Some(crate::vector::GeometryType::LineString));
    }
    #[test]
    fn dot_layer_names_stay_in_output_root() {
        for name in ["", ".", ".."] {
            let mut l = layer();
            l.name = name.into();
            let parts = partition(&[l], &PartitionOptions { feature_limit: Some(2), ..Default::default() }, VectorDriver::GPKG).unwrap();
            assert!(parts.iter().all(|p| !std::path::Path::new(&p.path).is_absolute()
                && !std::path::Path::new(&p.path).components().any(|c| c == std::path::Component::ParentDir)));
        }
    }

    /// The parts of a file, read whole or as a stream and written whole or as streams, are those of
    /// [`partition`] each written alone: for each input and output format, way to partition, and
    /// integer width.
    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn parts_written_are_those_of_the_layers_partitioned_in_memory() {
        use crate::ops::concat::tests::{contents, stream_extensions};
        let extensions = stream_extensions();
        let text = |f: &str| f.to_string();
        let ways = [
            PartitionOptions { fields: vec![text("state")], ..Default::default() },
            PartitionOptions { fields: vec![text("n"), text("state")], feature_limit: Some(7), ..Default::default() },
            PartitionOptions {
                fields: vec![text("STATE")],
                scheme: PartitionScheme::Flat,
                omit_partitioned_fields: true,
                ..Default::default()
            },
            PartitionOptions { fields: vec![text("OGR_GEOMETRY")], ..Default::default() },
            PartitionOptions { feature_limit: Some(15), ..Default::default() },
            PartitionOptions { max_file_size: Some(1 << 20), ..Default::default() },
        ];
        for input in &extensions {
            for wide in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let mut l = Layer::new("zones").with_epsg(4326);
                l.geom_type = Some(crate::vector::GeometryType::Point);
                for (name, t) in [("state", FieldType::Text), ("n", FieldType::Integer), ("note", FieldType::Text)] {
                    l.add_field(FieldDef::new(name, t));
                }
                for i in 0..40i64 {
                    let state = if i % 9 == 0 { FieldValue::Null } else { FieldValue::Text(["TN", "a/b", "é"][i as usize % 3].into()) };
                    let n = if wide && i == 39 { 5_000_000_000 } else { i % 2 };
                    // Long enough for the size limit to cut, in one of the inputs.
                    let note = FieldValue::Text("x".repeat(if *input == "csv" { 40_000 } else { 9 } + i as usize));
                    let geometry = (i % 7 != 0).then(|| Geometry::point(2.0 + i as f64 * 1e-3, 45.0));
                    l.push(Feature { fid: i as u64, geometry, attributes: vec![state, FieldValue::Integer(n), note] });
                }
                let src = dir.path().join(format!("zones.{input}")).to_str().unwrap().to_string();
                crate::write_vector(&[l], &src, &Default::default()).unwrap();
                let layers = crate::open_vector(&src, &Default::default()).unwrap().into_resolved_layers();
                for output in &extensions {
                    let options =
                        crate::VectorWriteOptions { driver: VectorDriver::for_extension(&format!("a.{output}")), ..Default::default() };
                    let driver = options.driver.unwrap();
                    // The size limit for the input with long texts, the other ways for the others, the wide
                    // integers where they are looked at.
                    for (n, o) in ways.iter().enumerate().filter(|(n, _)| (*n == 5) == (*input == "csv") && (!wide || [1, 5].contains(n))) {
                        let label = format!("{input} to {output}, wide {wide}, way {n}");
                        let root = |name: &str| dir.path().join(format!("{name}-{output}-{n}"));
                        let want = partition(&layers, o, driver).unwrap();
                        assert!(want.len() > 1 || n == 3, "{label}");
                        for p in &want {
                            let path = root("want").join(&p.path);
                            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                            crate::write_vector(std::slice::from_ref(&p.layer), path.to_str().unwrap(), &options).unwrap();
                        }
                        let check = |name: &str, written: Vec<String>| {
                            let paths: Vec<_> = want.iter().map(|p| root(name).join(&p.path).to_string_lossy().into_owned()).collect();
                            assert_eq!(written, paths, "{label}, {name}");
                            let folders: std::collections::BTreeSet<_> =
                                want.iter().map(|p| std::path::Path::new(&p.path).parent().unwrap().to_path_buf()).collect();
                            for folder in folders {
                                let files = |name: &str| {
                                    let mut files = contents(&root(name).join(&folder));
                                    files.retain(|f| f.0 != ".terrio-partition");
                                    files
                                };
                                assert!(files(name) == files("want"), "{label}, {name}, {}", folder.display());
                            }
                        };
                        let to = |name: &str| root(name).to_string_lossy().into_owned();
                        let create = PartitionWriteMode::Create;
                        check("layers", partition_to_dir(&layers, &to("layers"), o, &options, create).unwrap());
                        let file = partition_file_to_dir(&src, &Default::default(), &to("file"), o, &options, create).unwrap();
                        check("file", file.unwrap_or_else(|| panic!("{label} is not streamed")));
                        let rules = Rules::new(o, driver).unwrap();
                        let mut sorted = Sorted::default();
                        let mut splitter = Splitter::new(&rules, &layers[0], &types_of(&layers[0])).unwrap();
                        sorted.add(&mut splitter, &layers[0].features).unwrap();
                        sorted.splitters.push(splitter);
                        check("streams", sorted.write(&to("streams"), o.scheme, &options, create, 0).unwrap());
                    }
                }
            }
        }
    }

    /// The threads that write the parts keep the thread limit and the options of the caller.
    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn parts_are_written_with_the_settings_of_the_caller() {
        let tmp = tempfile::tempdir().unwrap();
        let mut many = Layer::new("many");
        many.add_field(crate::vector::FieldDef::new("k", FieldType::Integer));
        (0..40).for_each(|k| many.push(Feature { fid: k, geometry: None, attributes: vec![FieldValue::Integer(k as i64)] }));
        let write = crate::VectorWriteOptions { driver: Some(VectorDriver::GeoJSON), ..Default::default() };
        let o = PartitionOptions { fields: vec!["k".into()], ..Default::default() };
        let dir = tmp.path().join("parts");
        crate::config::with_options(&[("TERRIO_TEST_PARTITION", "caller")], || {
            crate::par::with_thread_limit(2, || partition_to_dir(&[many], dir.to_str().unwrap(), &o, &write, PartitionWriteMode::Create))
                .unwrap()
        });
        let helpers = crate::par::HELPERS.lock().unwrap();
        let limits: Vec<_> = helpers.iter().filter(|(tag, _)| tag.as_deref() == Some("caller")).map(|(_, limit)| *limit).collect();
        assert!(limits.len() >= 40 && limits.iter().all(|l| *l == Some(2)), "{limits:?}");
    }

    /// An input that cannot be read to its end leaves the output that is there.
    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn a_failed_read_leaves_the_output_to_overwrite() {
        let tmp = tempfile::tempdir().unwrap();
        let at = |name: &str| tmp.path().join(name).to_string_lossy().into_owned();
        let write = crate::VectorWriteOptions { driver: Some(VectorDriver::GeoJSON), ..Default::default() };
        let o = PartitionOptions { fields: vec!["state".into()], ..Default::default() };
        let written = partition_to_dir(&[layer()], &at("parts"), &o, &write, PartitionWriteMode::Create).unwrap();
        let before: Vec<_> = written.iter().map(|p| std::fs::read(p).unwrap()).collect();
        let feature = r#"{"type":"Feature","properties":{"state":"TN"},"geometry":null}"#;
        std::fs::write(at("cut.geojsonl"), format!("{feature}\n{feature}\n{{\"type\":\"Fea")).unwrap();
        let overwrite = PartitionWriteMode::Overwrite;
        assert!(partition_file_to_dir(&at("cut.geojsonl"), &Default::default(), &at("parts"), &o, &write, overwrite).is_err());
        assert_eq!(written.iter().map(|p| std::fs::read(p).unwrap()).collect::<Vec<_>>(), before);
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn hive_overwrite_refuses_unrelated_nested_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("parts");
        let write = crate::VectorWriteOptions { driver: Some(VectorDriver::GPKG), ..Default::default() };
        let options = PartitionOptions { fields: vec!["state".into()], ..Default::default() };
        let written = partition_to_dir(&[layer()], root.to_str().unwrap(), &options, &write, PartitionWriteMode::Create).unwrap();
        let notes = std::path::Path::new(&written[0]).parent().unwrap().join("notes.txt");
        std::fs::write(&notes, "keep me").unwrap();
        assert!(partition_to_dir(&[layer()], root.to_str().unwrap(), &options, &write, PartitionWriteMode::Overwrite).is_err());
        assert_eq!(std::fs::read_to_string(notes).unwrap(), "keep me");
    }

    #[test]
    fn limit_only_hive_output_can_be_overwritten() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("parts");
        let options = PartitionOptions { feature_limit: Some(1), ..Default::default() };
        let write = crate::VectorWriteOptions { driver: Some(VectorDriver::GPKG), ..Default::default() };
        let written = partition_to_dir(&[layer()], root.to_str().unwrap(), &options, &write, PartitionWriteMode::Create).unwrap();
        // An append that was killed leaves its lock file.
        let part = std::path::Path::new(&written[0]);
        let lock = format!(".{}{}", part.file_name().unwrap().to_str().unwrap(), crate::update_lock::SUFFIX);
        std::fs::write(part.with_file_name(lock), "").unwrap();
        partition_to_dir(&[layer()], root.to_str().unwrap(), &options, &write, PartitionWriteMode::Overwrite).unwrap();
        // Another file with that ending is not one.
        for name in ["notes.terrio-lock", ".notes.txt.terrio-lock"] {
            let notes = part.with_file_name(name);
            std::fs::write(&notes, "keep me").unwrap();
            assert!(partition_to_dir(&[layer()], root.to_str().unwrap(), &options, &write, PartitionWriteMode::Overwrite).is_err());
            assert_eq!(std::fs::read_to_string(&notes).unwrap(), "keep me");
            std::fs::remove_file(notes).unwrap();
        }
    }

    #[test]
    fn flat_overwrite_preserves_unrelated_files_and_invalid_options() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("parts");
        std::fs::create_dir(&root).unwrap();
        let notes = root.join("notes.txt");
        std::fs::write(&notes, "keep me").unwrap();
        let write = crate::VectorWriteOptions { driver: Some(VectorDriver::GPKG), ..Default::default() };
        let options = PartitionOptions { scheme: PartitionScheme::Flat, feature_limit: Some(2), ..Default::default() };
        assert!(partition_to_dir(&[layer()], root.to_str().unwrap(), &options, &write, PartitionWriteMode::Overwrite).is_err());
        assert_eq!(std::fs::read_to_string(notes).unwrap(), "keep me");
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn empty_input_creates_and_overwrites_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("parts");
        let mut empty = Layer::new("empty").with_epsg(4326);
        empty.add_field(FieldDef::new("state", FieldType::Text));
        let o = PartitionOptions { fields: vec!["state".into()], ..Default::default() };
        let write = crate::VectorWriteOptions { driver: Some(VectorDriver::GeoJSON), ..Default::default() };
        assert!(partition_to_dir(&[empty.clone()], root.to_str().unwrap(), &o, &write, PartitionWriteMode::Create).unwrap().is_empty());
        assert!(root.join(".terrio-partition").is_file());
        // Overwriting an existing partitioned directory with an empty layer preserves a valid marker.
        partition_to_dir(&[layer()], root.to_str().unwrap(), &o, &write, PartitionWriteMode::Overwrite).unwrap();
        assert!(partition_to_dir(&[empty], root.to_str().unwrap(), &o, &write, PartitionWriteMode::Overwrite).unwrap().is_empty());
        assert!(root.join(".terrio-partition").is_file());
        // A follow-up overwrite recognizes the marker.
        assert!(!partition_to_dir(&[layer()], root.to_str().unwrap(), &o, &write, PartitionWriteMode::Overwrite).unwrap().is_empty());
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn partition_file_to_dir_refuses_overwriting_input_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("parts");
        let o = PartitionOptions { fields: vec!["state".into()], ..Default::default() };
        let write = crate::VectorWriteOptions { driver: Some(VectorDriver::GeoJSON), ..Default::default() };
        let written = partition_to_dir(&[layer()], root.to_str().unwrap(), &o, &write, PartitionWriteMode::Create).unwrap();
        let before = std::fs::read(&written[0]).unwrap();
        let err =
            partition_file_to_dir(&written[0], &Default::default(), root.to_str().unwrap(), &o, &write, PartitionWriteMode::Overwrite)
                .unwrap_err()
                .to_string();
        assert!(err.contains("contains the input dataset"), "{err}");
        assert_eq!(std::fs::read(&written[0]).unwrap(), before);
    }

    #[cfg(unix)]
    #[test]
    fn streamed_write_respects_update_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("parts");
        let o = PartitionOptions { fields: vec!["state".into()], ..Default::default() };
        let write = crate::VectorWriteOptions { driver: Some(VectorDriver::GeoJSON), ..Default::default() };
        let rules = Rules::new(&o, VectorDriver::GeoJSON).unwrap();
        let l = layer();
        let mut sorted = Sorted::default();
        let mut splitter = Splitter::new(&rules, &l, &types_of(&l)).unwrap();
        sorted.add(&mut splitter, &l.features).unwrap();
        sorted.splitters.push(splitter);
        let target = root.join("my%20layer/state=TN/part_0000000001.json");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        let _lock = crate::update_lock::UpdateLock::beside(target.to_str().unwrap()).unwrap().unwrap();
        let err = sorted.write(root.to_str().unwrap(), o.scheme, &write, PartitionWriteMode::Append, 0).unwrap_err().to_string();
        assert!(err.contains("is being updated by another"), "{err}");
        assert!(!target.exists());
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn append_mode_handles_case_colliding_groups() {
        let tmp = tempfile::tempdir().unwrap();
        let mut l = Layer::new("states").with_epsg(4326);
        l.add_field(FieldDef::new("state", FieldType::Text));
        for (i, s) in ["TN", "tn"].iter().enumerate() {
            l.push(Feature {
                fid: i as u64,
                geometry: Some(Geometry::point(i as f64, 0.0)),
                attributes: vec![FieldValue::Text((*s).into())],
            });
        }
        let write = crate::VectorWriteOptions { driver: Some(VectorDriver::GeoJSON), ..Default::default() };
        for (name, scheme) in [("hive", PartitionScheme::Hive), ("flat", PartitionScheme::Flat)] {
            let root = tmp.path().join(name);
            let o = PartitionOptions { fields: vec!["state".into()], scheme, feature_limit: Some(1), ..Default::default() };
            let written =
                partition_to_dir(std::slice::from_ref(&l), root.to_str().unwrap(), &o, &write, PartitionWriteMode::Append).unwrap();
            assert_eq!(written.len(), 2, "{name}");
            if scheme == PartitionScheme::Flat {
                assert!(written[0].ends_with("states_TN_0000000001.json"), "{written:?}");
                assert!(written[1].ends_with("states_tn_0000000002.json"), "{written:?}");
            }
            for p in &written {
                let layers = crate::open_vector(p, &Default::default()).unwrap().into_resolved_layers();
                assert_eq!(layers[0].len(), 1, "{name}: {p}");
            }
        }
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn cityjson_with_geojson_extension_falls_back_when_inferring_driver() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("model.geojson");
        let city = r#"{"type":"CityJSON","version":"2.0","transform":{"scale":[1,1,1],"translate":[0,0,0]},"vertices":[[0,0,0],[1,0,0],[1,1,0]],"CityObjects":{"b1":{"type":"Building","geometry":[{"type":"MultiSurface","lod":"1","boundaries":[[[0,1,2]]]}]}}}"#;
        std::fs::write(&src, city).unwrap();
        let o = PartitionOptions { feature_limit: Some(1), ..Default::default() };
        // Without an explicit output driver, a CityJSON file named `.geojson` falls back so the
        // caller writes CityJSON rather than mislabeling it as GeoJSON.
        assert!(
            partition_file_to_dir(
                src.to_str().unwrap(),
                &Default::default(),
                tmp.path().join("inferred").to_str().unwrap(),
                &o,
                &Default::default(),
                PartitionWriteMode::Create,
            )
            .unwrap()
            .is_none()
        );
        // With an explicit GeoJSON output driver, CityJSON features are parsed as CityJSON and
        // written as GeoJSON.
        let write = crate::VectorWriteOptions { driver: Some(VectorDriver::GeoJSON), ..Default::default() };
        let written = partition_file_to_dir(
            src.to_str().unwrap(),
            &Default::default(),
            tmp.path().join("explicit").to_str().unwrap(),
            &o,
            &write,
            PartitionWriteMode::Create,
        )
        .unwrap()
        .unwrap();
        assert_eq!(written.len(), 1);
        let out = crate::open_vector(&written[0], &Default::default()).unwrap().into_resolved_layers();
        assert_eq!(out[0].name, "CityJSON");
        assert_eq!(out[0].len(), 1);
    }
}
