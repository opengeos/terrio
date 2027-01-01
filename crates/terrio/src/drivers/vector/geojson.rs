// Written to match the behavior of:
//   GDAL v3.13.3:
//     ogr/ogrsf_frmts/geojson/ogrgeojsonreader.cpp
//     ogr/ogrsf_frmts/geojson/ogrgeojsonwritelayer.cpp
// No code is translated from these sources.

//! GeoJSON, read and written as GDAL does.
//!
//! Reading: fields in the order the properties first appear, typed from their JSON values
//! (integers, reals, booleans, ISO 8601 dates and date-times, strings; objects become JSON text,
//! and arrays lists of GDAL's list types held as JSON arrays, or JSON text: see
//! [`super::geojson_lists`]), string feature ids as a leading `id` field and integer ids as feature ids, and the
//! CRS from a GeoJSON 2008 `crs` member; without one, EPSG:4326, or EPSG:4979 when the layer's
//! geometry type has heights, as GDAL infers the type (see [`LayerGeom`]).
//!
//! Writing keeps the layer's coordinates and names its CRS in a `crs` member when it is not
//! WGS 84. A retained CRS that cannot be named is refused rather than silently omitted;
//! [`GeoJsonOptions::rfc7946`] reprojects to WGS 84 instead and
//! orients polygon rings counter-clockwise, like GDAL's `RFC7946=YES`.

use super::geojson_lists::{self, State, Typing};
use crate::crs::SpatialRef;
use crate::ops::vector_schema::OgrType;
use crate::vector::{Coord, Curve, CurveSegment, Feature, FieldDef, FieldType, FieldValue, Geometry, Layer, Ring, Surface};
use crate::{Error, Result};
use serde_json::{Map, Value, json};

/// Options for formatting a single [`Geometry`] as a GeoJSON or JSON-FG geometry object
/// (matching GDAL 3.13.3's `OGR_G_ExportToJson`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GeoJsonGeometryOptions {
    /// Preserve ISO SQL/MM circular-arc curve geometry types (`CircularString`, `CompoundCurve`,
    /// `CurvePolygon`, `MultiCurve`, `MultiSurface`) as JSON-FG geometry objects (GDAL's
    /// `ALLOW_CURVE=YES`). When `false` (default), curved geometries are linearized to RFC 7946
    /// GeoJSON types.
    pub allow_curve: bool,
    /// Enforce RFC 7946 polygon ring winding order (exterior counter-clockwise, holes clockwise).
    /// Default `false` (preserves input vertex order, matching `OGR_G_ExportToJson`).
    pub rfc7946: bool,
    /// Maximum angular step in degrees when linearizing circular arcs (`allow_curve == false`).
    /// `None` uses GDAL's default of `4.0` degrees.
    pub max_angle_step_deg: Option<f64>,
}

/// Options for writing GeoJSON and GeoJSON text sequences.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GeoJsonOptions {
    /// Write RFC 7946 GeoJSON: coordinates reprojected to WGS 84, no `crs` member,
    /// counter-clockwise exterior rings (GDAL's `RFC7946=YES`).
    pub rfc7946: bool,
    /// The field written as each feature's `id` member instead of a property (GDAL's
    /// `ID_FIELD`). A layer without that field is written without `id` members, as by GDAL.
    pub id_field: Option<String>,
    /// The JSON type of the `id` member written from [`Self::id_field`] (GDAL's `ID_TYPE`). By
    /// default (`AUTO`), a number for integer and boolean fields and a string otherwise.
    pub id_type: Option<GeoJsonIdType>,
}

/// The JSON type of a feature's `id` member (GDAL's `ID_TYPE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeoJsonIdType {
    /// A string; `""` for a null value.
    String,
    /// An integer: text read as C's `atoi` reads it, reals truncated, `0` for a null value.
    Integer,
}

impl GeoJsonOptions {
    /// The GeoJSON 2008 name of the layer's CRS, or no member for WGS 84, unknown CRS or
    /// RFC 7946 output. Refuses a retained definition without a name the reader can resolve,
    /// so writing cannot silently label unchanged coordinates as WGS 84 or create unreadable output.
    pub fn crs_name(&self, layer: &Layer) -> Result<Option<String>> {
        let srs = SpatialRef::from_layer(layer);
        if self.rfc7946 || srs.is_unknown() || srs.epsg == Some(4326) {
            return Ok(None);
        }
        let name = srs
            .authority()
            .filter(|(authority, _)| *authority != "EPSG")
            .or_else(|| super::naming_epsg(layer).map(|code| ("EPSG", code)))
            .map(|(authority, code)| format!("urn:ogc:def:crs:{authority}::{code}"))
            .filter(|name| SpatialRef::parse_literal(name).is_ok())
            .ok_or_else(|| {
                Error::Unsupported(
                    "GeoJSON cannot name this layer's CRS: reproject to EPSG:4326 (RFC7946=YES), or use a format that stores CRS definitions"
                        .into(),
                )
            })?;
        Ok(Some(name))
    }

    /// Sets an option by its GDAL name: `RFC7946` (YES/NO), `ID_FIELD` (a field name) or
    /// `ID_TYPE` (`AUTO`, `String` or `Integer`). Returns `false` for other names.
    pub fn set(&mut self, key: &str, value: &str) -> Result<bool> {
        match key.to_ascii_uppercase().as_str() {
            "RFC7946" => self.rfc7946 = crate::config::is_yes(value),
            "ID_FIELD" => self.id_field = (!value.is_empty()).then(|| value.to_string()),
            "ID_TYPE" => {
                self.id_type = match value.to_ascii_uppercase().as_str() {
                    "AUTO" => None,
                    "STRING" => Some(GeoJsonIdType::String),
                    "INTEGER" => Some(GeoJsonIdType::Integer),
                    _ => return Err(Error::InvalidArgument(format!("ID_TYPE must be AUTO, String or Integer, not '{value}'"))),
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

/// The field written as each feature's `id` member: its index and whether the member is an
/// integer.
#[derive(Debug, Clone, Copy)]
struct IdColumn {
    index: usize,
    integer: bool,
}

impl IdColumn {
    /// The `id` column `options` asks for, when `fields` has it.
    fn of(fields: &[FieldDef], options: &GeoJsonOptions) -> Option<Self> {
        let name = options.id_field.as_deref()?;
        let index = fields.iter().position(|f| f.name == name)?;
        let integer = match options.id_type {
            Some(GeoJsonIdType::Integer) => true,
            Some(GeoJsonIdType::String) => false,
            None => matches!(fields[index].field_type, FieldType::Integer | FieldType::Boolean),
        };
        Some(Self { index, integer })
    }

    /// The `id` member written for a value of the field, as GDAL writes it.
    fn value(self, v: &FieldValue) -> Value {
        if self.integer {
            json!(match v {
                FieldValue::Integer(x) => *x,
                FieldValue::Boolean(b) => i64::from(*b),
                FieldValue::Float(x) if x.is_finite() => x.trunc() as i64,
                FieldValue::Text(s) | FieldValue::Date(s) | FieldValue::DateTime(s) => atoi(s),
                _ => 0,
            })
        } else {
            json!(match v {
                FieldValue::Null => String::new(),
                FieldValue::Integer(x) => x.to_string(),
                FieldValue::Float(x) => x.to_string(),
                FieldValue::Boolean(b) => u8::from(*b).to_string(),
                FieldValue::Text(s) | FieldValue::Date(s) | FieldValue::DateTime(s) => s.clone(),
                FieldValue::Blob(b) => b.iter().map(|x| format!("{x:02X}")).collect(),
            })
        }
    }
}

/// The integer at the start of `s`, as C's `atoi` reads it: `0` when there is none. As GDAL's
/// 64-bit parse does, a magnitude too large for `i64` saturates.
fn atoi(s: &str) -> i64 {
    // C's `isspace` characters, not Unicode's whitespace.
    let s = s.trim_start_matches([' ', '\t', '\n', '\x0B', '\x0C', '\r']);
    let (sign, digits) = match s.as_bytes().first() {
        Some(b'-') => (-1, &s[1..]),
        Some(b'+') => (1, &s[1..]),
        _ => (1, s),
    };
    let end = digits.find(|c: char| !c.is_ascii_digit()).unwrap_or(digits.len());
    let magnitude = &digits[..end];
    match magnitude.parse::<i64>() {
        Ok(n) => sign * n,
        // No digits at all, which `parse` rejects too.
        Err(_) if magnitude.is_empty() => 0,
        Err(_) if sign < 0 => i64::MIN,
        Err(_) => i64::MAX,
    }
}

/// Reads a GeoJSON file.
pub fn read(path: &str) -> Result<Layer> {
    if let Some(layer) = read_collection(path)? {
        return Ok(layer);
    }
    let stem = std::path::Path::new(path).file_stem().and_then(|s| s.to_str()).unwrap_or("layer");
    parse(&std::fs::read(path)?, stem)
}

/// The layer of a file that holds a FeatureCollection, read from the file feature by feature, so
/// that memory never holds its text. `None` for anything else, which [`parse`] takes whole, and for
/// a pipe, which gives its bytes only once.
pub(crate) fn read_collection(path: &str) -> Result<Option<Layer>> {
    let Some(len) = std::fs::metadata(path).ok().filter(|m| m.is_file()).map(|m| m.len()) else { return Ok(None) };
    reserve_parse_memory(usize::try_from(len).unwrap_or(usize::MAX), "GeoJSON")?;
    let stem = std::path::Path::new(path).file_stem().and_then(|s| s.to_str()).unwrap_or("layer");
    // Opened once, so that both passes read one document even if another replaces it meanwhile.
    let file = std::fs::File::open(path)?;
    let open = || {
        let mut file = file.try_clone()?;
        std::io::Seek::rewind(&mut file)?;
        Ok(file)
    };
    // Rewritten in place, it may have given each pass another document.
    let before = stamp(&file);
    Ok(crate::stream::read_geojson_collection(open, stem, || stamp(&file) == before).unwrap_or(None))
}

/// What tells that an open file was written to: its length and modification time.
fn stamp(file: &std::fs::File) -> Option<(u64, Option<std::time::SystemTime>)> {
    file.metadata().ok().map(|m| (m.len(), m.modified().ok()))
}

/// Parses GeoJSON. `default_name` names a layer whose collection has no `name`.
pub fn parse(bytes: &[u8], default_name: &str) -> Result<Layer> {
    let text = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    reserve_parse_memory(text.len(), "GeoJSON")?;
    // A FeatureCollection is read feature by feature, so that memory holds the layer and a batch of
    // features rather than the document's tree; anything else, and any document the scan cannot take
    // as the whole parse would, is parsed whole, errors included. The scan skips a byte order mark
    // itself.
    if let Ok(Some(layer)) = crate::stream::read_geojson_collection(|| Ok(bytes), default_name, || true) {
        return Ok(layer);
    }
    parse_tree(text, default_name)
}

/// [`parse`] of a document read whole into a tree of values.
fn parse_tree(bytes: &[u8], default_name: &str) -> Result<Layer> {
    let doc: Value = serde_json::from_slice(bytes).map_err(|e| Error::InvalidData(format!("GeoJSON: {e}")))?;
    check_integers(&doc)?;
    let features: Vec<&Value> = match doc["type"].as_str() {
        Some("FeatureCollection") => doc["features"].as_array().map(|a| a.iter().collect()).unwrap_or_default(),
        Some("Feature") => vec![&doc],
        Some(_) => vec![&doc],
        None => return Err(Error::InvalidData("GeoJSON: no type".into())),
    };
    let mut schema = SchemaScan::default();
    for f in &features {
        schema.observe(f);
    }
    if !matches!(doc["type"].as_str(), Some("FeatureCollection" | "Feature")) {
        // A bare geometry: GDAL types the layer from the geometry it reads
        // (`OGRGeoJSONLayer::DetectGeometryType()`), 3-D when a position has a height.
        schema.geom = LayerGeom::of_read_geometry(&doc);
    }
    let crs = read_crs_member(doc.get("crs"), "GeoJSON")?;
    let mut layer = schema.geojson_layer(doc["name"].as_str().unwrap_or(default_name), crs);
    let reader = FeatureDecoder::new(&layer, &schema);
    for (n, f) in features.iter().enumerate() {
        layer.push(reader.feature(n as u64, f));
    }
    declare(schema.geom);
    declare_lists(&layer, &schema);
    Ok(layer)
}

/// Reads a GeoJSON 2008 CRS member, distinguishing absent, explicitly unknown and invalid CRS.
pub(crate) fn read_crs_member(member: Option<&Value>, format: &str) -> Result<Option<SpatialRef>> {
    let Some(member) = member else { return Ok(None) };
    if member.is_null() {
        return Ok(Some(SpatialRef::default()));
    }
    let name = member["properties"]["name"]
        .as_str()
        .filter(|_| member["type"] == "name")
        .ok_or_else(|| Error::InvalidData(format!("{format}: invalid crs member {member}")))?;
    SpatialRef::parse_literal(name)
        .map(Some)
        .map_err(|error| Error::InvalidData(format!("{format}: cannot resolve crs member {name:?}: {error}")))
}

/// A rejected explicit CRS must not become a fallback reader's implicit WGS 84.
pub(crate) fn is_crs_refusal(error: &Error) -> bool {
    matches!(error, Error::InvalidData(message) if [
        "GeoJSON: invalid crs member", "GeoJSON: cannot resolve crs member",
        "TopoJSON: invalid crs member", "TopoJSON: cannot resolve crs member",
    ].iter().any(|prefix| message.contains(prefix)))
}

/// The memory parsing GeoJSON takes per byte of input, at most for common files: the document's
/// values and the layer built from them come to about 15 bytes per byte for points with a few
/// properties (measured on 200,000 features).
pub(super) const PARSE_MEMORY_PER_BYTE: usize = 16;

/// Reserves, and releases, the address space parsing `len` bytes of GeoJSON takes, so that a
/// document too large for the memory available fails with an error rather than aborting the
/// process when an allocation fails half-way through the parse.
pub(super) fn reserve_parse_memory(len: usize, format: &str) -> Result<()> {
    let need = len.saturating_mul(PARSE_MEMORY_PER_BYTE);
    let mut probe: Vec<u8> = Vec::new();
    probe.try_reserve_exact(need).map_err(|_| {
        Error::ResourceLimit(format!("{format}: parsing {len} bytes needs about {need} bytes of memory, more than is available"))
    })
}

/// The fields of GeoJSON features, inferred as GDAL infers them: a scan of every feature.
#[derive(Debug, Default, Clone)]
pub(crate) struct SchemaScan {
    /// Some feature has a string `id`: ids become a leading `id` field.
    string_ids: bool,
    /// The first feature is a STAC item: foreign members become fields.
    stac: Option<bool>,
    /// The fields in the order they first appear, with the summaries of their values' kinds,
    /// which tell their types, and of their values' OGR types, which tell their list types.
    kinds: Vec<(String, KindFold, Typing)>,
    /// The layer's geometry type as GDAL infers it, for the default CRS.
    geom: LayerGeom,
    /// Integers at the ends of the 64-bit range are integers, as GDAL's TopoJSON reader reads
    /// them, rather than the clamped reals of its GeoJSON reader.
    exact_int64_ends: bool,
    /// Some record is not of type `Feature`: its root is typed as a geometry, which [`parse`]
    /// does not do for a member of a collection's `features`.
    pub(crate) non_feature: bool,
}

/// What the schema scan needs of a feature, without building its geometry: its id, properties,
/// whether it is a STAC item, and its geometry's type. A member given twice keeps its last value,
/// as json-c (GDAL's parser) and `serde_json::Value` keep it.
#[derive(Default)]
struct Probe {
    record_type: Value,
    id: Value,
    properties: Value,
    stac_version: bool,
    geometry: Option<GeomType>,
}

/// The members of features and geometries the scan reads; any other is `Other`. Identified
/// without allocating, as derived field identifiers are.
enum Key {
    Id,
    Properties,
    StacVersion,
    Geometry,
    Type,
    Coordinates,
    Geometries,
    Measures,
    Other,
}

impl<'de> serde::Deserialize<'de> for Key {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl serde::de::Visitor<'_> for V {
            type Value = Key;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a member name")
            }
            fn visit_str<E>(self, k: &str) -> std::result::Result<Key, E> {
                Ok(match k {
                    "id" => Key::Id,
                    "properties" => Key::Properties,
                    "stac_version" => Key::StacVersion,
                    "geometry" => Key::Geometry,
                    "type" => Key::Type,
                    "coordinates" => Key::Coordinates,
                    "geometries" => Key::Geometries,
                    "measures" => Key::Measures,
                    _ => Key::Other,
                })
            }
        }
        d.deserialize_identifier(V)
    }
}

/// The visits of a visitor that reads every JSON value but arrays as `$v` (objects drained).
macro_rules! other_values {
    ($t:ty, $v:expr) => {
        fn visit_bool<E>(self, _: bool) -> std::result::Result<$t, E> {
            Ok($v)
        }
        fn visit_i64<E>(self, _: i64) -> std::result::Result<$t, E> {
            Ok($v)
        }
        fn visit_u64<E>(self, _: u64) -> std::result::Result<$t, E> {
            Ok($v)
        }
        fn visit_f64<E>(self, _: f64) -> std::result::Result<$t, E> {
            Ok($v)
        }
        fn visit_str<E>(self, _: &str) -> std::result::Result<$t, E> {
            Ok($v)
        }
        fn visit_unit<E>(self) -> std::result::Result<$t, E> {
            Ok($v)
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> std::result::Result<$t, A::Error> {
            while map.next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?.is_some() {}
            Ok($v)
        }
    };
}

impl<'de> serde::Deserialize<'de> for Probe {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = Probe;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a GeoJSON feature")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> std::result::Result<Probe, A::Error> {
                let mut p = Probe::default();
                while let Some(key) = map.next_key::<Key>()? {
                    match key {
                        Key::Type => p.record_type = map.next_value()?,
                        Key::Id => p.id = map.next_value()?,
                        Key::Properties => p.properties = map.next_value()?,
                        Key::StacVersion => {
                            map.next_value::<serde::de::IgnoredAny>()?;
                            p.stac_version = true;
                        }
                        Key::Geometry => p.geometry = map.next_value::<GeomField>()?.0.map(|g| g.geom_type(false)),
                        _ => {
                            map.next_value::<serde::de::IgnoredAny>()?;
                        }
                    }
                }
                Ok(p)
            }
        }
        d.deserialize_map(V)
    }
}

/// GDAL's names of GeoJSON geometry types (`asAssocGeometryTypes`), matched without case.
const GEOMETRY_TYPES: [&str; 12] = [
    "Point",
    "LineString",
    "Polygon",
    "MultiPoint",
    "MultiLineString",
    "MultiPolygon",
    "GeometryCollection",
    "CircularString",
    "CompoundCurve",
    "CurvePolygon",
    "MultiCurve",
    "MultiSurface",
];

/// The types whose height GDAL takes from their first member's (`geometries`).
const COLLECTION_TYPES: [&str; 5] = ["GeometryCollection", "CompoundCurve", "CurvePolygon", "MultiCurve", "MultiSurface"];

/// A geometry's type as GDAL's `OGRGeoJSONGetOGRGeometryType()` infers it: the index of its
/// name in [`GEOMETRY_TYPES`] (`None` for `wkbUnknown`) and whether it has a height.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GeomType {
    base: Option<usize>,
    z: bool,
}

/// The layer geometry type GDAL infers from the features' geometries in turn
/// (`OGRGeoJSONUpdateLayerGeomType()`): none yet; one type, with a height when any geometry of it
/// had one; or `wkbUnknown` once two types differ (or one is unknown), which nothing changes after.
/// Folding a sequence gives the same result in any grouping, so scans of parts merge.
///
/// GDAL also tells measured types apart (JSON-FG `measures`), which can make a layer of one base
/// type `wkbUnknown`; that distinction is not kept here, only the measures' effect on heights.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum LayerGeom {
    /// No geometry yet.
    #[default]
    Empty,
    /// One geometry type: its index in [`GEOMETRY_TYPES`], and whether it has a height.
    Known(usize, bool),
    /// Mixed or unknown types (`wkbUnknown`, which has no height).
    Unknown,
}

impl LayerGeom {
    /// The layer type after a geometry of type `t`.
    fn add(self, t: GeomType) -> Self {
        let next = match t.base {
            Some(b) => LayerGeom::Known(b, t.z),
            None => LayerGeom::Unknown,
        };
        self.merge(next)
    }

    /// The layer type of these geometries followed by `other`'s.
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (LayerGeom::Empty, x) | (x, LayerGeom::Empty) => x,
            (LayerGeom::Known(a, za), LayerGeom::Known(b, zb)) if a == b => LayerGeom::Known(a, za || zb),
            _ => LayerGeom::Unknown,
        }
    }

    /// Whether the type has a height (`OGR_GT_HasZ()`).
    pub(crate) fn has_z(self) -> bool {
        matches!(self, LayerGeom::Known(_, true))
    }

    /// The type's name as pyogrio names GDAL's (`read_info`'s `geometry_type`, measures
    /// dropped): `"Unknown"` before any geometry too, the type GDAL's GeoJSON layers start with.
    fn name(self) -> String {
        match self {
            LayerGeom::Known(b, z) => format!("{}{}", GEOMETRY_TYPES[b], if z { " Z" } else { "" }),
            LayerGeom::Empty | LayerGeom::Unknown => "Unknown".to_string(),
        }
    }

    /// The type of a layer of one geometry read by GDAL (a bare geometry document): its own type,
    /// 3-D when any position has a third value (`OGRGeoJSONReadRawPoint()`, collections made 3-D
    /// by any 3-D member).
    fn of_read_geometry(g: &Value) -> Self {
        fn any_height(v: &Value) -> bool {
            match v {
                Value::Array(a) => {
                    let is_position = a.len() >= 2 && a.iter().all(Value::is_number);
                    if is_position { a.len() >= 3 } else { a.iter().any(any_height) }
                }
                _ => false,
            }
        }
        fn has_height(g: &Value) -> bool {
            any_height(&g["coordinates"]) || g["geometries"].as_array().is_some_and(|m| m.iter().any(has_height))
        }
        let Some(base) = g["type"].as_str().and_then(|k| GEOMETRY_TYPES.iter().position(|t| t.eq_ignore_ascii_case(k))) else {
            return LayerGeom::Empty;
        };
        if geometry(g).is_none() {
            return LayerGeom::Empty;
        }
        LayerGeom::Known(base, has_height(g))
    }
}

thread_local! {
    /// The layer geometry types declared on this thread inside [`with_declared_geometry_types`];
    /// `None` outside it.
    static DECLARED: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
}

/// Runs `f`, an open of vector datasets, and returns with its result the layer geometry type
/// GDAL's GeoJSON and GeoJSONSeq drivers declare (`OGR_L_GetGeomType()`, named as pyogrio names
/// it: `"Point Z"`, `"Unknown"`) for each layer of those formats that `f` read on this thread, in
/// reading order.
///
/// GDAL types such a layer from its features' geometry objects, not from the geometries it reads:
/// a line whose first position has two values makes a `LineString` layer even when a later
/// position has a height, a geometry of a type GDAL does not know makes the layer `Unknown`, and a
/// layer without geometries is `Unknown`. The layers terrio returns have no declared type with
/// heights, so the type is returned beside them, as [`crate::warnings`] are.
pub fn with_declared_geometry_types<T>(f: impl FnOnce() -> T) -> (T, Vec<String>) {
    /// Restores the enclosing call's record, also when `f` panics.
    struct Scope(Option<Vec<String>>);
    impl Drop for Scope {
        fn drop(&mut self) {
            let outer = self.0.take();
            DECLARED.with(|d| *d.borrow_mut() = outer);
        }
    }
    let scope = Scope(DECLARED.with(|d| d.replace(Some(Vec::new()))));
    let out = f();
    let declared = DECLARED.with(|d| d.borrow_mut().take()).unwrap_or_default();
    drop(scope);
    (out, declared)
}

thread_local! {
    /// The list fields of the layers read on this thread inside [`with_list_types`].
    static LISTS: std::cell::RefCell<Option<ListTypes>> = const { std::cell::RefCell::new(None) };
}

/// The OGR types of list fields, by layer name, then field name.
pub(crate) type ListTypes = Vec<(String, Vec<(String, OgrType)>)>;

/// Runs `f`, returning with its result the list fields of the GeoJSON layers it read on this
/// thread: each layer's name with the OGR types of its list fields. They are also recorded for an
/// enclosing call, whose dataset may hold those layers.
pub(crate) fn with_list_types<T>(f: impl FnOnce() -> T) -> (T, ListTypes) {
    /// Restores the enclosing call's record with these layers added, also when `f` panics.
    struct Scope(Option<ListTypes>);
    impl Drop for Scope {
        fn drop(&mut self) {
            let inner = LISTS.with(|d| d.borrow_mut().take()).unwrap_or_default();
            let outer = self.0.take().map(|mut o| {
                o.extend(inner);
                o
            });
            LISTS.with(|d| *d.borrow_mut() = outer);
        }
    }
    let scope = Scope(LISTS.with(|d| d.replace(Some(Vec::new()))));
    let out = f();
    let lists = LISTS.with(|d| d.borrow().clone()).unwrap_or_default();
    drop(scope);
    (out, lists)
}

/// Records the list fields of a layer read (see [`with_list_types`]).
pub(crate) fn declare_lists(layer: &Layer, scan: &SchemaScan) {
    let types = scan.list_types();
    if !types.is_empty() {
        declare_list_types(&layer.name, types);
    }
}

/// Records what a layer read from a whole document declares (see [`with_declared_geometry_types`]
/// and [`with_list_types`]).
pub(crate) fn declare_read(layer: &Layer, scan: &SchemaScan) {
    declare(scan.geom);
    declare_lists(layer, scan);
}

/// Records the OGR types of the list fields of a layer read by any driver (see
/// [`with_list_types`]).
pub(crate) fn declare_list_types(layer: &str, types: Vec<(String, OgrType)>) {
    LISTS.with(|d| {
        if let Some(lists) = d.borrow_mut().as_mut() {
            lists.push((layer.to_string(), types));
        }
    });
}

/// Forgets the list fields recorded on this thread for the layers named, which a read left out
/// (see [`with_list_types`]).
pub(crate) fn forget_list_types(layers: &[String]) {
    if layers.is_empty() {
        return;
    }
    LISTS.with(|d| {
        if let Some(lists) = d.borrow_mut().as_mut() {
            lists.retain(|(name, _)| !layers.contains(name));
        }
    });
}

/// Records the type GDAL declares for a layer read with these geometries (see
/// [`with_declared_geometry_types`]).
fn declare(geom: LayerGeom) {
    DECLARED.with(|d| {
        if let Some(types) = d.borrow_mut().as_mut() {
            types.push(geom.name());
        }
    });
}

/// What `OGRGeoJSONGetOGRGeometryType()` reads of a geometry object: its `type`, the length of
/// its first position, its first member, and its `measures` member.
#[derive(Debug, Default)]
struct GeomProbe {
    kind: Option<String>,
    /// The length of the first array down the first elements of `coordinates` (see
    /// [`first_position`]); `None` when `coordinates` is not a non-empty array.
    first_len: Option<usize>,
    /// The first element of `geometries`, when it is an object.
    member: Option<Box<GeomProbe>>,
    /// `json_object_get_boolean(measures.enabled)`, when `measures` is given.
    measures: Option<bool>,
}

impl GeomProbe {
    /// The type GDAL infers, with `upper_m` the measures flag of the geometry containing it.
    fn geom_type(&self, upper_m: bool) -> GeomType {
        const UNKNOWN: GeomType = GeomType { base: None, z: false };
        let Some(kind) = self.kind.as_deref() else { return UNKNOWN };
        let Some(base) = GEOMETRY_TYPES.iter().position(|t| t.eq_ignore_ascii_case(kind)) else { return UNKNOWN };
        let m = self.measures.unwrap_or(upper_m);
        let z = if COLLECTION_TYPES.iter().any(|t| t.eq_ignore_ascii_case(kind)) {
            self.member.as_ref().is_some_and(|g| g.geom_type(m).z)
        } else {
            matches!((m, self.first_len), (false, Some(3)) | (true, Some(4)))
        };
        GeomType { base: Some(base), z }
    }
}

/// A `geometry` member (any JSON value) as GDAL's type inference reads it: a probe for an object,
/// `None` for anything else (a null geometry, or one that is not an object).
struct GeomField(Option<GeomProbe>);

impl<'de> serde::Deserialize<'de> for GeomField {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = GeomField;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_bool<E>(self, _: bool) -> std::result::Result<GeomField, E> {
                Ok(GeomField(None))
            }
            fn visit_i64<E>(self, _: i64) -> std::result::Result<GeomField, E> {
                Ok(GeomField(None))
            }
            fn visit_u64<E>(self, _: u64) -> std::result::Result<GeomField, E> {
                Ok(GeomField(None))
            }
            fn visit_f64<E>(self, _: f64) -> std::result::Result<GeomField, E> {
                Ok(GeomField(None))
            }
            fn visit_str<E>(self, _: &str) -> std::result::Result<GeomField, E> {
                Ok(GeomField(None))
            }
            fn visit_unit<E>(self) -> std::result::Result<GeomField, E> {
                Ok(GeomField(None))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<GeomField, A::Error> {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(GeomField(None))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> std::result::Result<GeomField, A::Error> {
                let mut g = GeomProbe::default();
                while let Some(key) = map.next_key::<Key>()? {
                    match key {
                        Key::Type => g.kind = map.next_value::<Value>()?.as_str().map(str::to_string),
                        Key::Coordinates => g.first_len = map.next_value::<FirstPosition>()?.0,
                        Key::Geometries => g.member = map.next_value::<FirstMember>()?.0.map(Box::new),
                        Key::Measures => {
                            let v = map.next_value::<Value>()?;
                            g.measures = (!v.is_null()).then(|| json_c_boolean(&v["enabled"]));
                        }
                        _ => {
                            map.next_value::<serde::de::IgnoredAny>()?;
                        }
                    }
                }
                Ok(GeomField(Some(g)))
            }
        }
        d.deserialize_any(V)
    }
}

/// json-c's `json_object_get_boolean()`: false for null, objects and arrays.
fn json_c_boolean(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
        Value::String(s) => !s.is_empty(),
        _ => false,
    }
}

/// The first element of `geometries`, read as a geometry; `None` for an empty array, a first
/// element that is not an object, or a value that is not an array.
struct FirstMember(Option<GeomProbe>);

impl<'de> serde::Deserialize<'de> for FirstMember {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = FirstMember;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<FirstMember, A::Error> {
                let first = seq.next_element::<GeomField>()?.and_then(|g| g.0);
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(FirstMember(first))
            }
            other_values!(FirstMember, FirstMember(None));
        }
        d.deserialize_any(V)
    }
}

/// `coordinates` as `OGRGeoJSONGetOGRGeometryType()` reads it: down the first elements while
/// they are non-empty arrays, the length of the last array reached (the first position's).
/// `None` when `coordinates` is not a non-empty array.
struct FirstPosition(Option<usize>);

/// An element of nested coordinates: a non-empty array, with the length of the first position
/// found down its first elements, or anything else.
enum Nested {
    Array(usize),
    Other,
}

/// The first position's length in a JSON array, or `None` for an empty one.
fn first_position<'de, A: serde::de::SeqAccess<'de>>(mut seq: A) -> std::result::Result<Option<usize>, A::Error> {
    match seq.next_element::<Nested>()? {
        None => Ok(None),
        Some(Nested::Array(n)) => {
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
            Ok(Some(n))
        }
        Some(Nested::Other) => {
            let mut n = 1;
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                n += 1;
            }
            Ok(Some(n))
        }
    }
}

impl<'de> serde::Deserialize<'de> for Nested {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = Nested;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, seq: A) -> std::result::Result<Nested, A::Error> {
                Ok(first_position(seq)?.map_or(Nested::Other, Nested::Array))
            }
            other_values!(Nested, Nested::Other);
        }
        d.deserialize_any(V)
    }
}

impl<'de> serde::Deserialize<'de> for FirstPosition {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = FirstPosition;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, seq: A) -> std::result::Result<FirstPosition, A::Error> {
                Ok(FirstPosition(first_position(seq)?))
            }
            other_values!(FirstPosition, FirstPosition(None));
        }
        d.deserialize_any(V)
    }
}

impl SchemaScan {
    /// Adds a feature (a `Feature` object or a bare geometry).
    pub(crate) fn observe(&mut self, f: &Value) {
        let stac = *self.stac.get_or_insert_with(|| f.get("stac_version").is_some());
        self.string_ids |= f["id"].is_string();
        // GDAL types the layer from each feature's `geometry` object (`GenerateFeatureDefn()`).
        if let Some(GeomField(Some(g))) = f.get("geometry").and_then(|g| <GeomField as serde::Deserialize>::deserialize(g).ok()) {
            self.geom = self.geom.add(g.geom_type(false));
        }
        for (k, v) in attributes_of(f, stac) {
            self.add_kind(&k, v);
        }
    }

    /// Adds a feature given by its JSON text, decoding only its id and properties unless it is
    /// a STAC item.
    pub(crate) fn observe_raw(&mut self, raw: &[u8]) -> Result<()> {
        self.observe_raw_kind(raw, false)
    }

    /// Adds a sequence record, refusing collections and non-GeoJSON objects before decoding.
    pub(crate) fn observe_seq_raw(&mut self, raw: &[u8]) -> Result<()> {
        self.observe_raw_kind(raw, true)
    }

    fn observe_raw_kind(&mut self, raw: &[u8], sequence: bool) -> Result<()> {
        let err = |e: serde_json::Error| {
            if sequence { super::document_error("GeoJSONSeq", e) } else { Error::InvalidData(format!("GeoJSON: {e}")) }
        };
        if self.stac.is_none() || self.stac == Some(true) {
            let v: Value = serde_json::from_slice(raw).map_err(err)?;
            if sequence {
                validate_seq_type(&v["type"])?;
            }
            if v["type"].as_str() != Some("Feature") {
                self.observe_root_geometry(raw)?;
            }
            self.observe(&v);
            return Ok(());
        }
        let p: Probe = serde_json::from_slice(raw).map_err(err)?;
        if sequence {
            validate_seq_type(&p.record_type)?;
        }
        if p.record_type.as_str() != Some("Feature") {
            self.observe_root_geometry(raw)?;
        }
        let _ = p.stac_version;
        self.string_ids |= p.id.is_string();
        if let Some(t) = p.geometry {
            self.geom = self.geom.add(t);
        }
        if let Value::Object(props) = &p.properties {
            for (k, v) in props {
                self.add_kind(k, v);
            }
        }
        Ok(())
    }

    /// Infers a root geometry by the same declared-type rules at every record position.
    fn observe_root_geometry(&mut self, raw: &[u8]) -> Result<()> {
        self.non_feature = true;
        let root: GeomField = serde_json::from_slice(raw).map_err(|error| Error::InvalidData(format!("GeoJSON: {error}")))?;
        if let Some(geometry) = root.0 {
            self.geom = self.geom.add(geometry.geom_type(false));
        }
        Ok(())
    }

    /// Whether a feature has been observed.
    pub(crate) fn started(&self) -> bool {
        self.stac.is_some()
    }

    /// An empty scan that decodes features as this one does (STAC items or not).
    pub(crate) fn empty_like(&self) -> Self {
        Self {
            string_ids: false,
            stac: self.stac,
            kinds: Vec::new(),
            geom: LayerGeom::Empty,
            exact_int64_ends: self.exact_int64_ends,
            non_feature: false,
        }
    }

    /// Adds the scan of the features that follow those of this scan.
    pub(crate) fn merge(&mut self, other: SchemaScan) {
        self.string_ids |= other.string_ids;
        self.non_feature |= other.non_feature;
        self.geom = self.geom.merge(other.geom);
        if self.stac.is_none() {
            self.stac = other.stac;
        }
        for (k, t, typing) in other.kinds {
            match self.kinds.iter_mut().find(|(n, ..)| *n == k) {
                Some((_, prev, prev_typing)) => {
                    prev.followed_by(&t);
                    prev_typing.then(&typing);
                }
                None => self.kinds.push((k, t, typing)),
            }
        }
    }

    fn add_kind(&mut self, k: &str, v: &Value) {
        let clamped_reals = !self.exact_int64_ends;
        let t = kind(v, clamped_reals);
        let string = match t {
            Some(Kind::Date) => State::Date,
            Some(Kind::DateTime) => State::DateTime,
            Some(Kind::Time) => State::Time,
            _ => State::String,
        };
        let i = match self.kinds.iter().position(|(n, ..)| n == k) {
            Some(i) => i,
            None => {
                self.kinds.push((k.to_string(), KindFold::default(), Typing::default()));
                self.kinds.len() - 1
            }
        };
        self.kinds[i].1.add(t);
        if let Some(c) = geojson_lists::class(v, string, clamped_reals) {
            self.kinds[i].2.add(c);
        }
    }

    /// The list type of each field that holds lists (see [`geojson_lists`]).
    fn list_states(&self) -> impl Iterator<Item = (&str, State)> {
        self.kinds.iter().filter_map(|(k, _, typing)| typing.state().list_type().map(|_| (k.as_str(), typing.state())))
    }

    /// The OGR types of the fields that hold lists, by name.
    pub(crate) fn list_types(&self) -> Vec<(String, OgrType)> {
        self.list_states().filter_map(|(k, s)| s.list_type().map(|t| (k.to_string(), t))).collect()
    }

    /// A scan of the properties of TopoJSON features, which GDAL's TopoJSON reader types with its
    /// GeoJSON reader's code (`OGRGeoJSONReaderAddOrUpdateField`), reading integers at the ends of
    /// the 64-bit range as integers ([`Self::add_properties`]).
    pub(crate) fn topojson() -> Self {
        Self { exact_int64_ends: true, ..Self::default() }
    }

    /// Adds the properties of a feature read by another reader that types fields as GDAL's
    /// GeoJSON reader does (see [`Self::topojson`]).
    pub(crate) fn add_properties(&mut self, props: &Map<String, Value>) {
        for (k, v) in props {
            self.add_kind(k, v);
        }
    }

    /// The fields of the properties added, in the order they first appear: each name with its
    /// type, and its list type when it holds lists (then a field of JSON text).
    pub(crate) fn property_fields(&self) -> impl Iterator<Item = (&str, FieldType, Option<State>)> {
        self.kinds.iter().map(|(k, t, typing)| {
            let list = typing.state().list_type().map(|_| typing.state());
            let field_type = if list.is_some() { FieldType::Json } else { t.kind().map_or(FieldType::Text, Kind::field_type) };
            (k.as_str(), field_type, list)
        })
    }

    /// The layer a GeoJSON document's features make, without its features: without a `crs`
    /// member, in EPSG:4326, or EPSG:4979 when the layer's geometry type has heights, as GDAL's
    /// GeoJSON driver sets it ("If there is none defined, we use 4326 / 4979").
    pub(crate) fn geojson_layer(&self, name: &str, crs: Option<SpatialRef>) -> Layer {
        let mut layer = self.layer(name, crs.clone());
        if crs.is_none() && self.geom.has_z() {
            layer.set_crs_epsg(Some(4979));
        }
        layer
    }

    /// The layer the features make, without its features; WGS 84 (EPSG:4326) without a CRS,
    /// as GDAL's GeoJSONSeq driver has it whatever the heights.
    pub(crate) fn layer(&self, name: &str, crs: Option<SpatialRef>) -> Layer {
        let mut layer = Layer::new(name);
        if self.string_ids {
            layer.add_field(FieldDef::new("id", FieldType::Text));
        }
        for (k, t, _) in &self.kinds {
            if layer.schema.field_index(k).is_none() {
                layer.add_field(FieldDef::new(k, t.kind().map_or(FieldType::Text, Kind::field_type)));
            }
        }
        match crs {
            Some(s) => s.apply_to_layer(&mut layer),
            None => layer.set_crs_epsg(Some(4326)),
        }
        layer
    }
}

/// Decodes features into the fields of a layer.
pub(crate) struct FeatureDecoder {
    names: Vec<String>,
    types: Vec<FieldType>,
    /// The type of each field that holds lists.
    lists: Vec<Option<State>>,
    string_ids: bool,
    stac: bool,
}

impl FeatureDecoder {
    pub(crate) fn new(layer: &Layer, scan: &SchemaScan) -> Self {
        let lists: Vec<(&str, State)> = scan.list_states().collect();
        Self {
            names: layer.schema.fields().iter().map(|f| f.name.clone()).collect(),
            types: layer.schema.fields().iter().map(|f| f.field_type).collect(),
            lists: layer
                .schema
                .fields()
                .iter()
                .map(|f| lists.iter().find(|(k, _)| *k == f.name && f.field_type == FieldType::Json).map(|(_, s)| *s))
                .collect(),
            string_ids: scan.string_ids,
            stac: scan.stac.unwrap_or(false),
        }
    }

    /// The `n`-th feature (numbered from 0) of the collection.
    pub(crate) fn feature(&self, n: u64, f: &Value) -> Feature {
        let mut attributes = vec![FieldValue::Null; self.types.len()];
        if self.string_ids {
            attributes[0] = match &f["id"] {
                Value::Null => FieldValue::Null,
                Value::String(s) => FieldValue::Text(s.clone()),
                v => FieldValue::Text(v.to_string()),
            };
        }
        for (k, v) in attributes_of(f, self.stac) {
            if let Some(i) = self.names.iter().position(|n| *n == k).filter(|&i| !(self.string_ids && i == 0)) {
                attributes[i] = match self.lists[i] {
                    Some(s) => geojson_lists::value(v, s),
                    None => value(v, self.types[i]),
                };
            }
        }
        let fid = if self.string_ids { n } else { f["id"].as_u64().unwrap_or(n) };
        let geometry = if f["type"] == "Feature" { geometry(&f["geometry"]) } else { geometry(f) };
        Feature { fid, geometry, attributes }
    }

    /// Decodes features given by their JSON text, numbered from `first`, in parallel.
    pub(crate) fn features_raw(&self, first: u64, raw: &[Vec<u8>]) -> Result<Vec<Feature>> {
        crate::par::map_range(raw.len(), |i| {
            let v: Value = serde_json::from_slice(&raw[i]).map_err(|e| Error::InvalidData(format!("GeoJSON: {e}")))?;
            Ok(self.feature(first + i as u64, &v))
        })
        .into_iter()
        .collect()
    }
}

/// A feature's attributes: its properties and, for STAC items, its foreign members (all but
/// `type`, `id`, `geometry`, `bbox` and `properties`), each asset's members flattened to
/// `assets.<asset>.<member>`, as GDAL's `FOREIGN_MEMBERS=AUTO` reads them.
fn attributes_of(f: &Value, stac: bool) -> Vec<(String, &Value)> {
    let mut out: Vec<(String, &Value)> = f["properties"].as_object().into_iter().flatten().map(|(k, v)| (k.clone(), v)).collect();
    if !stac {
        return out;
    }
    for (k, v) in f.as_object().into_iter().flatten() {
        match k.as_str() {
            "type" | "id" | "geometry" | "bbox" | "properties" => {}
            "assets" if v.is_object() => {
                for (name, asset) in v.as_object().into_iter().flatten() {
                    for (m, mv) in asset.as_object().into_iter().flatten() {
                        out.push((format!("assets.{name}.{m}"), mv));
                    }
                }
            }
            _ => out.push((k.clone(), v)),
        }
    }
    out
}

/// The type of a property value, as GDAL infers it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Integer,
    Real,
    Boolean,
    Date,
    DateTime,
    /// A time of day: GDAL's `OFTTime`, held as text.
    Time,
    String,
    /// JSON text: objects, arrays, and fields mixing strings with other values (GDAL's string
    /// fields of the `JSON` subtype).
    Json,
}

impl Kind {
    fn field_type(self) -> FieldType {
        match self {
            Kind::Integer => FieldType::Integer,
            Kind::Real => FieldType::Float,
            Kind::Boolean => FieldType::Boolean,
            Kind::Date => FieldType::Date,
            Kind::DateTime => FieldType::DateTime,
            Kind::Time | Kind::String => FieldType::Text,
            Kind::Json => FieldType::Json,
        }
    }
}

/// The digits of `s` from `from`, `n` of them, as a number.
fn digits(s: &[u8], from: usize, n: usize) -> Option<u32> {
    let d = s.get(from..from + n)?;
    d.iter().all(u8::is_ascii_digit).then(|| d.iter().fold(0, |a, c| a * 10 + u32::from(c - b'0')))
}

/// `YYYY-MM-DD` (or with `/`), a valid month and day, as GDAL's `OGRParseDate` takes it.
fn is_date(b: &[u8]) -> bool {
    b.len() == 10
        && b[4] == b[7]
        && matches!(b[4], b'-' | b'/')
        && digits(b, 0, 4).is_some()
        && digits(b, 5, 2).is_some_and(|m| (1..=12).contains(&m))
        && digits(b, 8, 2).is_some_and(|d| (1..=31).contains(&d))
}

/// `HH:MM:SS[.sss]` followed by nothing, `Z` or an offset (`+HH`, `+HHMM`, `+HH:MM`).
fn is_time(b: &[u8]) -> bool {
    if !(b.len() >= 8
        && b[2] == b':'
        && b[5] == b':'
        && digits(b, 0, 2).is_some_and(|h| h <= 23)
        && digits(b, 3, 2).is_some_and(|m| m <= 59)
        && digits(b, 6, 2).is_some_and(|s| s <= 61))
    {
        return false;
    }
    let mut rest = &b[8..];
    if let Some(frac) = rest.strip_prefix(b".") {
        let n = frac.iter().take_while(|c| c.is_ascii_digit()).count();
        if n == 0 {
            return false;
        }
        rest = &frac[n..];
    }
    match rest {
        [] | [b'Z'] => true,
        [b'+' | b'-', tz @ ..] => {
            matches!(tz.len(), 2 | 4 | 5) && (tz.len() != 5 || tz[2] == b':') && tz.iter().filter(|c| **c != b':').all(u8::is_ascii_digit)
        }
        _ => false,
    }
}

/// A date, `T` or a space, and a time. Bytes, not `str` slices: text that is not ASCII must not
/// split a character.
fn is_datetime(b: &[u8]) -> bool {
    b.len() >= 19 && is_date(&b[..10]) && (b[10] == b'T' || b[10] == b' ') && is_time(&b[11..])
}

/// The kind of a value; `clamped_reals` reads integers at the ends of the 64-bit range as reals,
/// as GDAL's GeoJSON reader takes them for clamped ones.
fn kind(v: &Value, clamped_reals: bool) -> Option<Kind> {
    Some(match v {
        Value::Null => return None,
        Value::Bool(_) => Kind::Boolean,
        Value::Number(n) if clamped_reals && geojson_lists::clamped(n) => Kind::Real,
        Value::Number(n) if n.is_i64() || n.is_u64() => Kind::Integer,
        Value::Number(_) => Kind::Real,
        Value::String(s) if is_datetime(s.as_bytes()) => Kind::DateTime,
        Value::String(s) if is_date(s.as_bytes()) => Kind::Date,
        Value::String(s) if s.len() <= 32 && is_time(s.as_bytes()) => Kind::Time,
        Value::String(_) => Kind::String,
        _ => Kind::Json,
    })
}

/// The kind of a field holding values of two kinds, as GDAL widens field types: booleans fold
/// into numbers, integers into reals, dates into date-times, and dates and times mixed with
/// strings into strings; strings mixed with anything else, and anything mixed with JSON, make
/// JSON text.
fn merge(a: Option<Kind>, b: Option<Kind>) -> Option<Kind> {
    use Kind as K;
    Some(match (a, b) {
        (a, None) => return a,
        (None, b) => return b,
        (Some(a), Some(b)) if a == b => a,
        (Some(K::Integer | K::Boolean), Some(K::Integer | K::Boolean)) => K::Integer,
        (Some(K::Integer | K::Real | K::Boolean), Some(K::Integer | K::Real | K::Boolean)) => K::Real,
        (Some(K::Date | K::DateTime), Some(K::Date | K::DateTime)) => K::DateTime,
        (Some(K::String), Some(K::Date | K::DateTime | K::Time)) | (Some(K::Date | K::DateTime | K::Time), Some(K::String)) => K::String,
        _ => K::Json,
    })
}

/// The kinds a field widens to over consecutive values ([`merge`] folded in feature order), from
/// each kind the values before them may have left it: `merge` is not associative (a date then a
/// time make JSON, which a string keeps, where a time then a string make a string), so the
/// summaries of consecutive parts of the features compose exactly only as functions of the kind
/// coming in.
#[derive(Debug, Clone, Copy, PartialEq)]
struct KindFold([Option<Kind>; KindFold::STATES]);

impl KindFold {
    /// The kinds, in declaration order (`Kind as usize`).
    const KINDS: [Kind; 8] = [Kind::Integer, Kind::Real, Kind::Boolean, Kind::Date, Kind::DateTime, Kind::Time, Kind::String, Kind::Json];
    /// No kind yet (no value, or only nulls), then each kind.
    const STATES: usize = Self::KINDS.len() + 1;

    fn index(k: Option<Kind>) -> usize {
        k.map_or(0, |k| k as usize + 1)
    }

    /// The kind of the field after the values summarized, when none came before them.
    fn kind(&self) -> Option<Kind> {
        self.0[0]
    }

    /// Adds a value of kind `k` (`None` for null) after those summarized.
    fn add(&mut self, k: Option<Kind>) {
        for s in &mut self.0 {
            *s = merge(*s, k);
        }
    }

    /// Adds the values `next` summarizes after those summarized.
    fn followed_by(&mut self, next: &Self) {
        for s in &mut self.0 {
            *s = next.0[Self::index(*s)];
        }
    }
}

impl Default for KindFold {
    /// No values: each kind coming in is left as it is.
    fn default() -> Self {
        let mut states = [None; Self::STATES];
        for k in Self::KINDS {
            states[Self::index(Some(k))] = Some(k);
        }
        Self(states)
    }
}

/// A property's value in a field of type `t` that holds lists of type `list`, as GDAL's GeoJSON
/// reader sets it (`OGRGeoJSONReaderSetField`); see [`SchemaScan::property_fields`].
pub(crate) fn property_value(v: &Value, t: FieldType, list: Option<State>) -> FieldValue {
    match list {
        Some(s) => geojson_lists::value(v, s),
        None => value(v, t),
    }
}

fn value(v: &Value, t: FieldType) -> FieldValue {
    match (t, v) {
        (_, Value::Null) => FieldValue::Null,
        (FieldType::Integer, Value::Bool(b)) => FieldValue::Integer(i64::from(*b)),
        (FieldType::Integer, v) => v.as_i64().map_or(FieldValue::Null, FieldValue::Integer),
        (FieldType::Float, Value::Bool(b)) => FieldValue::Float(f64::from(u8::from(*b))),
        (FieldType::Float, v) => v.as_f64().map_or(FieldValue::Null, FieldValue::Float),
        (FieldType::Boolean, Value::Bool(b)) => FieldValue::Boolean(*b),
        (FieldType::Date, Value::String(s)) => FieldValue::Date(s.clone()),
        (FieldType::DateTime, Value::String(s)) => FieldValue::DateTime(s.clone()),
        (_, Value::String(s)) => FieldValue::Text(s.clone()),
        (_, v) => FieldValue::Text(v.to_string()),
    }
}

/// Fails on integers beyond the 64-bit signed range anywhere in a document, which GDAL's JSON
/// parser refuses ("Unrecognized number").
pub(crate) fn check_integers(v: &Value) -> Result<()> {
    match v {
        Value::Number(n) if n.is_u64() && !n.is_i64() => Err(Error::InvalidData(format!("GeoJSON: unrecognized number {n}"))),
        Value::Array(a) => a.iter().try_for_each(check_integers),
        Value::Object(o) => o.values().try_for_each(check_integers),
        _ => Ok(()),
    }
}

fn position(v: &Value) -> Option<Coord> {
    let a = v.as_array()?;
    Some(Coord { x: a.first()?.as_f64()?, y: a.get(1)?.as_f64()?, z: a.get(2).and_then(Value::as_f64), m: None })
}

fn positions(v: &Value) -> Vec<Coord> {
    let list = v.as_array().map_or(&[][..], Vec::as_slice);
    let mut out = Vec::with_capacity(list.len());
    out.extend(list.iter().filter_map(position));
    out
}

fn ring(v: &Value) -> Ring {
    crate::vector::open_ring(positions(v))
}

fn polygon(v: &Value) -> Option<(Ring, Vec<Ring>)> {
    let mut rings = v.as_array()?.iter().map(ring);
    let exterior = rings.next()?;
    Some((exterior, rings.collect()))
}

/// Maximum nesting depth accepted when parsing GeoJSON/JSON-FG geometry collections and curves.
const MAX_GEOMETRY_DEPTH: usize = 64;

/// Parses a GeoJSON or JSON-FG geometry object, returning `None` on invalid or unsupported input.
///
/// Use [`parse_geometry`] or [`parse_geometry_value`] when you need an explicit error explaining
/// why a geometry was rejected.
pub fn geometry(g: &Value) -> Option<Geometry> {
    let c = &g["coordinates"];
    let list = || c.as_array().into_iter().flatten();
    Some(match g["type"].as_str()? {
        "Point" => Geometry::Point(position(c)?),
        "MultiPoint" => Geometry::MultiPoint(positions(c)),
        "LineString" => Geometry::LineString(positions(c)),
        "MultiLineString" => Geometry::MultiLineString(list().map(positions).collect()),
        // GDAL reads `"coordinates": []` as an empty polygon (an empty exterior ring here).
        "Polygon" if c.as_array().is_some_and(Vec::is_empty) => {
            Geometry::Polygon { exterior: Ring::new(Vec::new()), interiors: Vec::new() }
        }
        "Polygon" => {
            let (exterior, interiors) = polygon(c)?;
            Geometry::Polygon { exterior, interiors }
        }
        "MultiPolygon" => Geometry::MultiPolygon(list().filter_map(polygon).collect()),
        "GeometryCollection" => {
            Geometry::GeometryCollection(g["geometries"].as_array().into_iter().flatten().filter_map(geometry).collect())
        }
        "CircularString" | "CompoundCurve" | "CurvePolygon" | "MultiCurve" | "MultiSurface" => parse_geometry_value(g).ok()?,
        _ => return None,
    })
}

/// Parses a single GeoJSON or JSON-FG geometry string into a [`Geometry`], returning a descriptive
/// error when the JSON or geometry structure is invalid (matching GDAL 3.13.3's
/// `OGR_G_CreateGeometryFromJson`).
///
/// Supports both plain RFC 7946 GeoJSON geometry types (`Point`, `MultiPoint`, `LineString`,
/// `MultiLineString`, `Polygon`, `MultiPolygon`, `GeometryCollection`) and JSON-FG circular-arc
/// curve types (`CircularString`, `CompoundCurve`, `CurvePolygon`, `MultiCurve`, `MultiSurface`).
/// Positions decode `[x, y]` or `[x, y, z]`; any extra elements beyond index 2 are validated as
/// finite numbers and ignored per RFC 7946 §3.1.1 (while JSON-FG `measures` members are rejected).
pub fn parse_geometry(json: &str) -> Result<Geometry> {
    let value: Value = serde_json::from_str(json).map_err(|e| Error::InvalidData(format!("GeoJSON/JSON-FG: invalid JSON: {e}")))?;
    parse_geometry_value(&value)
}

/// Parses a single GeoJSON or JSON-FG geometry [`serde_json::Value`] into a [`Geometry`],
/// returning a descriptive error when invalid (matching GDAL 3.13.3's
/// `OGR_G_CreateGeometryFromJson`).
pub fn parse_geometry_value(value: &Value) -> Result<Geometry> {
    parse_geometry_depth(value, 0)
}

fn parse_position_strict(v: &Value, kind: &str) -> Result<Coord> {
    let Some(a) = v.as_array() else {
        return Err(Error::InvalidData(format!("GeoJSON/JSON-FG {kind}: position must be a JSON array")));
    };
    if a.len() < 2 {
        return Err(Error::InvalidData(format!("GeoJSON/JSON-FG {kind}: position must have at least 2 coordinates, got {}", a.len())));
    }
    let num = |i: usize| -> Result<f64> {
        a[i].as_f64()
            .filter(|n| n.is_finite())
            .ok_or_else(|| Error::InvalidData(format!("GeoJSON/JSON-FG {kind}: coordinate at index {i} must be a finite number")))
    };
    let x = num(0)?;
    let y = num(1)?;
    let z = if a.len() >= 3 { Some(num(2)?) } else { None };
    for i in 3..a.len() {
        let _ = num(i)?;
    }
    Ok(Coord { x, y, z, m: None })
}

fn parse_positions_strict(v: &Value, kind: &str) -> Result<Vec<Coord>> {
    let Some(a) = v.as_array() else {
        return Err(Error::InvalidData(format!("GeoJSON/JSON-FG {kind}: coordinates must be a JSON array")));
    };
    a.iter().map(|p| parse_position_strict(p, kind)).collect()
}

fn parse_polygon_strict(v: &Value, kind: &str) -> Result<(Ring, Vec<Ring>)> {
    let Some(rings) = v.as_array() else {
        return Err(Error::InvalidData(format!("GeoJSON/JSON-FG {kind}: polygon coordinates must be an array of rings")));
    };
    if rings.is_empty() {
        return Ok((Ring::new(Vec::new()), Vec::new()));
    }
    let mut parsed = rings.iter().map(|r| parse_positions_strict(r, kind).map(crate::vector::open_ring));
    let exterior = parsed.next().transpose()?.unwrap_or_default();
    let interiors = parsed.collect::<Result<Vec<_>>>()?;
    Ok((exterior, interiors))
}

fn require_member<'a>(obj: &'a Map<String, Value>, member: &str, kind: &str) -> Result<&'a Value> {
    obj.get(member).ok_or_else(|| Error::InvalidData(format!("GeoJSON/JSON-FG {kind}: missing '{member}' member")))
}

fn require_geometries<'a>(obj: &'a Map<String, Value>, kind: &str) -> Result<&'a [Value]> {
    require_member(obj, "geometries", kind)?
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| Error::InvalidData(format!("GeoJSON/JSON-FG {kind}: 'geometries' must be a JSON array")))
}

fn parse_geometry_depth(value: &Value, depth: usize) -> Result<Geometry> {
    if depth > MAX_GEOMETRY_DEPTH {
        return Err(Error::InvalidData("GeoJSON/JSON-FG: geometry nesting depth exceeds limit".into()));
    }
    let Some(obj) = value.as_object() else {
        return Err(Error::InvalidData("GeoJSON/JSON-FG: geometry must be a JSON object".into()));
    };
    if obj.contains_key("measures") {
        return Err(Error::InvalidData("GeoJSON/JSON-FG: 'measures' member is not supported".into()));
    }
    let Some(kind) = obj.get("type").and_then(Value::as_str) else {
        return Err(Error::InvalidData("GeoJSON/JSON-FG: missing or non-string 'type' member".into()));
    };
    match kind.to_ascii_lowercase().as_str() {
        "point" => {
            let c = require_member(obj, "coordinates", "Point")?;
            Ok(Geometry::Point(parse_position_strict(c, "Point")?))
        }
        "multipoint" => {
            let c = require_member(obj, "coordinates", "MultiPoint")?;
            Ok(Geometry::MultiPoint(parse_positions_strict(c, "MultiPoint")?))
        }
        "linestring" => {
            let c = require_member(obj, "coordinates", "LineString")?;
            Ok(Geometry::LineString(parse_positions_strict(c, "LineString")?))
        }
        "multilinestring" => {
            let c = require_member(obj, "coordinates", "MultiLineString")?;
            let Some(lines) = c.as_array() else {
                return Err(Error::InvalidData("GeoJSON/JSON-FG MultiLineString: 'coordinates' must be an array of lines".into()));
            };
            let parsed = lines.iter().map(|l| parse_positions_strict(l, "MultiLineString")).collect::<Result<Vec<_>>>()?;
            Ok(Geometry::MultiLineString(parsed))
        }
        "polygon" => {
            let c = require_member(obj, "coordinates", "Polygon")?;
            let (exterior, interiors) = parse_polygon_strict(c, "Polygon")?;
            Ok(Geometry::Polygon { exterior, interiors })
        }
        "multipolygon" => {
            let c = require_member(obj, "coordinates", "MultiPolygon")?;
            let Some(polys) = c.as_array() else {
                return Err(Error::InvalidData("GeoJSON/JSON-FG MultiPolygon: 'coordinates' must be an array of polygons".into()));
            };
            let parsed = polys.iter().map(|p| parse_polygon_strict(p, "MultiPolygon")).collect::<Result<Vec<_>>>()?;
            Ok(Geometry::MultiPolygon(parsed))
        }
        "geometrycollection" => {
            let items = require_geometries(obj, "GeometryCollection")?;
            let parsed = items.iter().map(|g| parse_geometry_depth(g, depth + 1)).collect::<Result<Vec<_>>>()?;
            Ok(Geometry::GeometryCollection(parsed))
        }
        "circularstring" => {
            let c = require_member(obj, "coordinates", "CircularString")?;
            let cs = parse_positions_strict(c, "CircularString")?;
            if !crate::vector::curve::is_valid_circular_string_len(cs.len()) {
                return Err(Error::InvalidData(format!(
                    "JSON-FG CircularString: expected 0 or an odd number >= 3 of positions, got {}",
                    cs.len()
                )));
            }
            Ok(Geometry::CircularString(cs))
        }
        "compoundcurve" => {
            let items = require_geometries(obj, "CompoundCurve")?;
            let mut segs = Vec::with_capacity(items.len());
            let mut prev_end: Option<Coord> = None;
            for item in items {
                let seg = match parse_geometry_depth(item, depth + 1)? {
                    Geometry::LineString(cs) => CurveSegment::LineString(cs),
                    Geometry::CircularString(cs) => CurveSegment::CircularString(cs),
                    other => {
                        return Err(Error::InvalidData(format!(
                            "JSON-FG CompoundCurve: members must be LineString or CircularString, got {}",
                            other.geom_type().as_str()
                        )));
                    }
                };
                if let (Some(prev), Some(start)) = (&prev_end, seg.coords().first())
                    && !crate::vector::coord_spatial_eq(prev, start)
                {
                    return Err(Error::InvalidData("JSON-FG CompoundCurve: consecutive curve segments must be contiguous".into()));
                }
                if let Some(end) = seg.coords().last() {
                    prev_end = Some(end.clone());
                }
                segs.push(seg);
            }
            Ok(Geometry::CompoundCurve(segs))
        }
        "curvepolygon" => {
            let items = require_geometries(obj, "CurvePolygon")?;
            if items.is_empty() {
                return Ok(Geometry::CurvePolygon { exterior: Curve::LineString(Vec::new()), interiors: Vec::new() });
            }
            let mut rings = Vec::with_capacity(items.len());
            for item in items {
                let ring_curve = match parse_geometry_depth(item, depth + 1)? {
                    Geometry::LineString(cs) => Curve::LineString(cs),
                    Geometry::CircularString(cs) => Curve::CircularString(cs),
                    Geometry::CompoundCurve(segs) => Curve::CompoundCurve(segs),
                    other => {
                        return Err(Error::InvalidData(format!(
                            "JSON-FG CurvePolygon: rings must be LineString, CircularString, or CompoundCurve, got {}",
                            other.geom_type().as_str()
                        )));
                    }
                };
                if !ring_curve.is_closed() {
                    return Err(Error::InvalidData("JSON-FG CurvePolygon: ring must be closed".into()));
                }
                rings.push(ring_curve);
            }
            let mut iter = rings.into_iter();
            let exterior = iter.next().unwrap();
            Ok(Geometry::CurvePolygon { exterior, interiors: iter.collect() })
        }
        "multicurve" => {
            let items = require_geometries(obj, "MultiCurve")?;
            let mut curves = Vec::with_capacity(items.len());
            for item in items {
                let curve = match parse_geometry_depth(item, depth + 1)? {
                    Geometry::LineString(cs) => Curve::LineString(cs),
                    Geometry::CircularString(cs) => Curve::CircularString(cs),
                    Geometry::CompoundCurve(segs) => Curve::CompoundCurve(segs),
                    other => {
                        return Err(Error::InvalidData(format!(
                            "JSON-FG MultiCurve: members must be LineString, CircularString, or CompoundCurve, got {}",
                            other.geom_type().as_str()
                        )));
                    }
                };
                curves.push(curve);
            }
            Ok(Geometry::MultiCurve(curves))
        }
        "multisurface" => {
            let items = require_geometries(obj, "MultiSurface")?;
            let mut surfaces = Vec::with_capacity(items.len());
            for item in items {
                let surface = match parse_geometry_depth(item, depth + 1)? {
                    Geometry::Polygon { exterior, interiors } => Surface::Polygon { exterior, interiors },
                    Geometry::CurvePolygon { exterior, interiors } => Surface::CurvePolygon { exterior, interiors },
                    other => {
                        return Err(Error::InvalidData(format!(
                            "JSON-FG MultiSurface: members must be Polygon or CurvePolygon, got {}",
                            other.geom_type().as_str()
                        )));
                    }
                };
                surfaces.push(surface);
            }
            Ok(Geometry::MultiSurface(surfaces))
        }
        _ => Err(Error::InvalidData(format!("GeoJSON/JSON-FG: unsupported geometry type '{kind}'"))),
    }
}

/// Encodes a single [`Geometry`] as a GeoJSON or JSON-FG [`serde_json::Value`] (matching GDAL
/// 3.13.3's `OGR_G_ExportToJson`).
///
/// With `options.allow_curve == true`, circular-arc curve geometries (`CircularString`,
/// `CompoundCurve`, `CurvePolygon`, `MultiCurve`, `MultiSurface`) are emitted as JSON-FG geometry
/// objects; otherwise they are linearized to plain GeoJSON types.
pub fn geometry_to_value(geometry: &Geometry, options: &GeoJsonGeometryOptions) -> Result<Value> {
    if let Some(step) = options.max_angle_step_deg
        && (!step.is_finite() || step <= 0.0)
    {
        return Err(Error::InvalidArgument("max_angle_step_deg must be a positive finite number".into()));
    }
    validate_finite_geometry(geometry)?;
    encode_with_options(geometry, options, true)
}

fn validate_finite_geometry(geometry: &Geometry) -> Result<()> {
    if geometry.all_coords().iter().any(|c| !c.x.is_finite() || !c.y.is_finite() || c.z.is_some_and(|z| !z.is_finite())) {
        return Err(Error::InvalidData("GeoJSON/JSON-FG: non-finite coordinate cannot be serialized to JSON".into()));
    }
    Ok(())
}

/// Serializes a single [`Geometry`] as a GeoJSON or JSON-FG JSON string (matching GDAL 3.13.3's
/// `OGR_G_ExportToJson`).
pub fn format_geometry(geometry: &Geometry, options: &GeoJsonGeometryOptions) -> Result<String> {
    Ok(geometry_to_value(geometry, options)?.to_string())
}

/// Writes a layer as GeoJSON.
pub fn write(layer: &Layer, path: &str, options: &GeoJsonOptions) -> Result<()> {
    std::fs::write(path, to_string(layer, options)?)?;
    Ok(())
}

/// Encodes a layer as a GeoJSON FeatureCollection in its current CRS without reprojecting or
/// failing on unnamed CRSs (used for in-memory GeoJSON / `__geo_interface__` exports).
pub fn to_feature_collection_string(layer: &Layer) -> String {
    let fields = layer.schema.fields();
    let features: Vec<Value> = layer
        .features
        .iter()
        .map(|f| {
            let mut obj = feature_json(f, fields, false, None);
            if fields.is_empty()
                && let Some(map) = obj.as_object_mut()
            {
                map.insert("properties".into(), Value::Null);
            }
            obj
        })
        .collect();
    json!({
        "type": "FeatureCollection",
        "features": features,
    })
    .to_string()
}

/// Encodes a layer as a GeoJSON FeatureCollection.
pub fn to_string(layer: &Layer, options: &GeoJsonOptions) -> Result<String> {
    let mut w = CollectionEncoder::new(layer, options)?;
    let mut out = w.head();
    w.features(layer, &mut out)?;
    out.push_str(CollectionEncoder::TAIL);
    Ok(out)
}

/// Encodes a FeatureCollection piece by piece: its head, its features (in as many chunks as
/// needed), its tail. The text is the same as [`to_string`] gives.
pub(crate) struct CollectionEncoder {
    head: String,
    rfc7946: bool,
    id: Option<IdColumn>,
    reproject: Option<SpatialRef>,
    first: bool,
}

impl CollectionEncoder {
    /// The end of the collection.
    pub(crate) const TAIL: &str = "]}\n";

    /// An encoder for the features of `layer` (its fields and CRS; its features are not read).
    pub(crate) fn new(layer: &Layer, options: &GeoJsonOptions) -> Result<Self> {
        let srs = SpatialRef::from_layer(layer);
        let reproject =
            (options.rfc7946 && !srs.is_unknown() && srs.epsg != Some(4326)).then(|| SpatialRef::from_epsg(4326)).transpose()?;
        let mut doc = Map::new();
        doc.insert("type".into(), json!("FeatureCollection"));
        doc.insert("name".into(), json!(layer.name));
        if let Some(name) = options.crs_name(layer)? {
            doc.insert("crs".into(), json!({"type": "name", "properties": {"name": name}}));
        }
        let text = Value::Object(doc).to_string();
        let head = format!("{},\"features\":[", text.strip_suffix('}').unwrap_or(&text));
        Ok(Self { head, rfc7946: options.rfc7946, id: IdColumn::of(layer.schema.fields(), options), reproject, first: true })
    }

    /// The head of the collection, up to the opening of its `features` array.
    pub(crate) fn head(&self) -> String {
        self.head.clone()
    }

    /// Appends the features of a chunk (a layer with the fields given to [`Self::new`]).
    pub(crate) fn features(&mut self, chunk: &Layer, out: &mut String) -> Result<()> {
        let reprojected;
        let chunk = match &self.reproject {
            Some(dst) => {
                reprojected = crate::vector::reproject_layer(chunk, dst)?;
                &reprojected
            }
            None => chunk,
        };
        let fields = chunk.schema.fields();
        let (rfc, id) = (self.rfc7946, self.id);
        let texts = crate::par::map_range(chunk.features.len(), |i| feature_json(&chunk.features[i], fields, rfc, id).to_string());
        for t in texts {
            if !self.first {
                out.push(',');
            }
            self.first = false;
            // One feature per line, as GDAL writes it.
            out.push('\n');
            out.push_str(&t);
        }
        Ok(())
    }
}

/// A feature as a GeoJSON `Feature` object, with the `id` member `id` gives.
fn feature_json(f: &Feature, fields: &[FieldDef], rfc7946: bool, id: Option<IdColumn>) -> Value {
    let props: Map<String, Value> = fields
        .iter()
        .zip(&f.attributes)
        .enumerate()
        .filter(|&(i, _)| id.is_none_or(|c| c.index != i))
        .map(|(_, (d, v))| {
            let v = match v {
                FieldValue::Null => Value::Null,
                FieldValue::Integer(x) => json!(x),
                FieldValue::Float(x) if x.is_finite() => json!(x),
                FieldValue::Float(_) => Value::Null,
                FieldValue::Boolean(b) => json!(b),
                FieldValue::Text(s) if d.field_type == FieldType::Json => serde_json::from_str(s).unwrap_or_else(|_| json!(s)),
                FieldValue::Text(s) | FieldValue::Date(s) | FieldValue::DateTime(s) => json!(s),
                FieldValue::Blob(b) => json!(b.iter().map(|x| format!("{x:02X}")).collect::<String>()),
            };
            (d.name.clone(), v)
        })
        .collect();
    let mut feature = Map::new();
    feature.insert("type".into(), json!("Feature"));
    if let Some(c) = id {
        feature.insert("id".into(), c.value(f.attributes.get(c.index).unwrap_or(&FieldValue::Null)));
    }
    feature.insert("properties".into(), Value::Object(props));
    feature.insert("geometry".into(), f.geometry.as_ref().map_or(Value::Null, |g| encode(g, rfc7946)));
    Value::Object(feature)
}

/// Encodes GeoJSON text sequences (RFC 8142, GDAL's GeoJSONSeq): one feature per line, in
/// WGS 84 with counter-clockwise exterior rings, as GDAL writes them.
pub(crate) struct SeqEncoder {
    reproject: Option<SpatialRef>,
    id: Option<IdColumn>,
}

impl SeqEncoder {
    /// An encoder for the features of `layer`.
    pub(crate) fn new(layer: &Layer, options: &GeoJsonOptions) -> Result<Self> {
        let srs = SpatialRef::from_layer(layer);
        let reproject = (!srs.is_unknown() && srs.epsg != Some(4326)).then(|| SpatialRef::from_epsg(4326)).transpose()?;
        Ok(Self { reproject, id: IdColumn::of(layer.schema.fields(), options) })
    }

    /// Appends the features of a chunk, a line each.
    pub(crate) fn features(&self, chunk: &Layer, out: &mut String) -> Result<()> {
        let reprojected;
        let chunk = match &self.reproject {
            Some(dst) => {
                reprojected = crate::vector::reproject_layer(chunk, dst)?;
                &reprojected
            }
            None => chunk,
        };
        let fields = chunk.schema.fields();
        let id = self.id;
        for t in crate::par::map_range(chunk.features.len(), |i| feature_json(&chunk.features[i], fields, true, id).to_string()) {
            out.push_str(&t);
            out.push('\n');
        }
        Ok(())
    }
}

/// Encodes a layer as a GeoJSON text sequence.
pub fn to_seq_string(layer: &Layer, options: &GeoJsonOptions) -> Result<String> {
    let mut out = String::new();
    SeqEncoder::new(layer, options)?.features(layer, &mut out)?;
    Ok(out)
}

/// Parses a GeoJSON text sequence (one feature per line, optionally preceded by the record
/// separator). `name` names the layer; the CRS is WGS 84.
pub fn parse_seq(bytes: &[u8], name: &str) -> Result<Layer> {
    let mut scan = SchemaScan::default();
    let lines: Vec<&[u8]> = bytes.split(|&b| b == b'\n').map(seq_record).filter(|l| !l.is_empty()).collect();
    for l in &lines {
        scan.observe_seq_raw(l)?;
    }
    let mut layer = scan.layer(name, None);
    let decoder = FeatureDecoder::new(&layer, &scan);
    let raw: Vec<Vec<u8>> = lines.iter().map(|l| l.to_vec()).collect();
    layer.features = decoder.features_raw(0, &raw)?;
    declare(scan.geom);
    declare_lists(&layer, &scan);
    Ok(layer)
}

/// Requires a feature or geometry record, rather than decoding other objects as empty features.
fn validate_seq_type(kind: &Value) -> Result<()> {
    if matches!(
        kind.as_str(),
        Some("Feature" | "Point" | "MultiPoint" | "LineString" | "MultiLineString" | "Polygon" | "MultiPolygon" | "GeometryCollection")
    ) {
        Ok(())
    } else {
        Err(super::document_error("GeoJSONSeq", "expected a Feature or geometry record"))
    }
}

/// A line of a text sequence without its record separators and surrounding white space.
pub(crate) fn seq_record(line: &[u8]) -> &[u8] {
    let is_space = |b: &u8| b.is_ascii_whitespace() || *b == 0x1e;
    let start = line.iter().position(|b| !is_space(b)).unwrap_or(line.len());
    let end = line.iter().rposition(|b| !is_space(b)).map_or(start, |e| e + 1);
    &line[start..end]
}

fn pos(c: &Coord) -> Value {
    match c.z {
        Some(z) => json!([c.x, c.y, z]),
        None => json!([c.x, c.y]),
    }
}

/// A closed ring's positions; with `ccw`, exterior rings counter-clockwise and holes clockwise.
fn ring_json(r: &Ring, exterior: bool, ccw: bool) -> Value {
    let mut cs = r.0.clone();
    if ccw && (r.signed_area() > 0.0) != exterior {
        cs.reverse();
    }
    if crate::vector::ring_needs_closing(&cs) {
        cs.push(cs[0].clone());
    }
    Value::Array(cs.iter().map(pos).collect())
}

fn polygon_json(e: &Ring, hs: &[Ring], ccw: bool) -> Value {
    if e.0.is_empty() && hs.iter().all(|r| r.0.is_empty()) {
        return Value::Array(Vec::new());
    }
    Value::Array(std::iter::once(ring_json(e, true, ccw)).chain(hs.iter().map(|h| ring_json(h, false, ccw))).collect())
}

fn encode_curve_segment(seg: &CurveSegment) -> Value {
    match seg {
        CurveSegment::LineString(cs) => json!({"type": "LineString", "coordinates": cs.iter().map(pos).collect::<Vec<_>>()}),
        CurveSegment::CircularString(cs) => json!({"type": "CircularString", "coordinates": cs.iter().map(pos).collect::<Vec<_>>()}),
    }
}

fn encode_curve(c: &Curve, close_linear_ring: bool) -> Value {
    match c {
        Curve::LineString(cs) => {
            let mut pts = cs.clone();
            if close_linear_ring && crate::vector::ring_needs_closing(&pts) {
                pts.push(pts[0].clone());
            }
            json!({"type": "LineString", "coordinates": pts.iter().map(pos).collect::<Vec<_>>()})
        }
        Curve::CircularString(cs) => json!({"type": "CircularString", "coordinates": cs.iter().map(pos).collect::<Vec<_>>()}),
        Curve::CompoundCurve(segs) => json!({
            "type": "CompoundCurve",
            "geometries": segs.iter().map(encode_curve_segment).collect::<Vec<_>>(),
        }),
    }
}

fn reverse_curve_segment(seg: &CurveSegment) -> CurveSegment {
    match seg {
        CurveSegment::LineString(cs) => CurveSegment::LineString(cs.iter().rev().cloned().collect()),
        CurveSegment::CircularString(cs) => CurveSegment::CircularString(cs.iter().rev().cloned().collect()),
    }
}

fn reverse_curve(c: &Curve) -> Curve {
    match c {
        Curve::LineString(cs) => Curve::LineString(cs.iter().rev().cloned().collect()),
        Curve::CircularString(cs) => Curve::CircularString(cs.iter().rev().cloned().collect()),
        Curve::CompoundCurve(segs) => Curve::CompoundCurve(segs.iter().rev().map(reverse_curve_segment).collect()),
    }
}

fn curve_ring_signed_area(c: &Curve) -> f64 {
    let pts = match c {
        Curve::LineString(cs) => cs.clone(),
        Curve::CircularString(cs) => crate::vector::curve::linearize_circular_string(cs, crate::vector::curve::DEFAULT_ARC_STEP_DEG),
        Curve::CompoundCurve(segs) => crate::vector::curve::linearize_compound_curve(segs, crate::vector::curve::DEFAULT_ARC_STEP_DEG),
    };
    Ring(pts).signed_area()
}

fn encode_curve_ring(c: &Curve, exterior: bool, ccw: bool) -> Value {
    if ccw && !c.is_empty() && (curve_ring_signed_area(c) > 0.0) != exterior {
        let rev = reverse_curve(c);
        return encode_curve(&rev, true);
    }
    encode_curve(c, true)
}

fn encode_curve_polygon(exterior: &Curve, interiors: &[Curve], ccw: bool) -> Value {
    if exterior.is_empty() && interiors.iter().all(Curve::is_empty) {
        return json!({"type": "CurvePolygon", "geometries": []});
    }
    let rings: Vec<Value> =
        std::iter::once(encode_curve_ring(exterior, true, ccw)).chain(interiors.iter().map(|h| encode_curve_ring(h, false, ccw))).collect();
    json!({"type": "CurvePolygon", "geometries": rings})
}

fn encode_with_options(g: &Geometry, options: &GeoJsonGeometryOptions, validate_linearized: bool) -> Result<Value> {
    if !options.allow_curve && g.is_curved() {
        let linear = match options.max_angle_step_deg {
            Some(step) => g.to_linear_with_step(step),
            None => g.to_linear(),
        };
        if validate_linearized {
            validate_finite_geometry(&linear)?;
        }
        return encode_with_options(&linear, options, validate_linearized);
    }
    let ccw = options.rfc7946;
    Ok(match g {
        Geometry::Point(c) => json!({"type": "Point", "coordinates": pos(c)}),
        Geometry::MultiPoint(cs) => json!({"type": "MultiPoint", "coordinates": cs.iter().map(pos).collect::<Vec<_>>()}),
        Geometry::LineString(cs) => json!({"type": "LineString", "coordinates": cs.iter().map(pos).collect::<Vec<_>>()}),
        Geometry::MultiLineString(ls) => json!({
            "type": "MultiLineString",
            "coordinates": ls.iter().map(|l| l.iter().map(pos).collect::<Vec<_>>()).collect::<Vec<_>>(),
        }),
        Geometry::Polygon { exterior, interiors } => json!({"type": "Polygon", "coordinates": polygon_json(exterior, interiors, ccw)}),
        Geometry::MultiPolygon(ps) => {
            json!({"type": "MultiPolygon", "coordinates": ps.iter().map(|(e, h)| polygon_json(e, h, ccw)).collect::<Vec<_>>()})
        }
        Geometry::GeometryCollection(gs) => json!({
            "type": "GeometryCollection",
            "geometries": gs.iter().map(|g| encode_with_options(g, options, validate_linearized)).collect::<Result<Vec<_>>>()?,
        }),
        Geometry::CircularString(cs) => json!({"type": "CircularString", "coordinates": cs.iter().map(pos).collect::<Vec<_>>()}),
        Geometry::CompoundCurve(segs) => json!({
            "type": "CompoundCurve",
            "geometries": segs.iter().map(encode_curve_segment).collect::<Vec<_>>(),
        }),
        Geometry::CurvePolygon { exterior, interiors } => encode_curve_polygon(exterior, interiors, ccw),
        Geometry::MultiCurve(curves) => json!({
            "type": "MultiCurve",
            "geometries": curves.iter().map(|c| encode_curve(c, false)).collect::<Vec<_>>(),
        }),
        Geometry::MultiSurface(surfaces) => json!({
            "type": "MultiSurface",
            "geometries": surfaces
                .iter()
                .map(|s| match s {
                    Surface::Polygon { exterior, interiors } => {
                        json!({"type": "Polygon", "coordinates": polygon_json(exterior, interiors, ccw)})
                    }
                    Surface::CurvePolygon { exterior, interiors } => encode_curve_polygon(exterior, interiors, ccw),
                })
                .collect::<Vec<_>>(),
        }),
    })
}

fn encode(g: &Geometry, ccw: bool) -> Value {
    encode_with_options(g, &GeoJsonGeometryOptions { allow_curve: false, rfc7946: ccw, max_angle_step_deg: None }, false)
        .expect("geojson encode is infallible when validate_linearized is false")
}

#[cfg(test)]
mod tests {
    use super::GeoJsonOptions;

    #[test]
    fn rfc7946_reads_gdal_words_untrimmed() {
        for (word, expected) in
            [("YES", true), ("true", true), ("On", true), ("1", true), ("NO", false), ("False", false), ("off", false), ("0", false)]
        {
            let mut o = GeoJsonOptions { rfc7946: !expected, ..Default::default() };
            assert!(o.set("RFC7946", word).unwrap());
            assert_eq!(o.rfc7946, expected, "{word}");
        }
        for word in ["", "y", "2", "maybe", " YES", "YES "] {
            let mut o = GeoJsonOptions { rfc7946: true, ..Default::default() };
            assert!(o.set("RFC7946", word).unwrap());
            assert!(!o.rfc7946, "{word:?}");
        }
    }

    /// A file read feature by feature is the layer [`parse`] makes of its text, with the geometry
    /// type and list types it declares, or the error it gives: for feature collections of every
    /// shape of feature, and for the files that are read whole.
    #[test]
    fn a_collection_file_reads_as_the_document_parsed_whole() {
        let feature = |id: &str, geometry: &str, properties: &str| {
            format!(r#"{{"type":"Feature"{id},"geometry":{geometry},"properties":{properties}}}"#)
        };
        let point = |x: f64| format!(r#"{{"type":"Point","coordinates":[{x},2.5]}}"#);
        let wrap =
            |features: &[String], members: &str| format!(r#"{{"type":"FeatureCollection",{members}"features":[{}]}}"#, features.join(","));
        let mixed = [
            feature(
                r#","id":1"#,
                &point(1.0),
                r#"{"n":1,"x":1.5,"s":"a","b":true,"d":"2024-01-02","dt":"2024-01-02T03:04:05Z","l":[1,2],"o":{"k":1}}"#,
            ),
            feature(
                r#","id":"two""#,
                r#"{"type":"LineString","coordinates":[[0,0,5],[1,1,6]]}"#,
                r#"{"n":5000000000,"x":2,"s":null,"l":["a"],"t":"10:20:30"}"#,
            ),
            feature("", "null", r#"{"n":"text","x":1e3,"l":[1.5]}"#),
            feature(r#","id":3"#, r#"{"type":"Polygon","coordinates":[[[0,0],[1,0],[1,1],[0,0]]]}"#, "null"),
            feature(r#","id":12345678901"#, &point(3.0), "{}"),
        ];
        let stac = |id: &str| {
            format!(
                r#"{{"type":"Feature","stac_version":"1.0.0","id":"{id}","geometry":{},"bbox":[1,2,1,2],"properties":{{"datetime":"2024-01-01T00:00:00Z"}},"links":[],"assets":{{"a":{{"href":"x.tif"}}}}}}"#,
                point(1.0)
            )
        };
        let docs = vec![
            wrap(&mixed, ""),
            format!("\u{feff}{}", wrap(&mixed, "")),
            wrap(&mixed[..2], r#""name":"first","#),
            format!(r#"{{"type":"FeatureCollection","features":[{}],"name":"late","crs":{{"type":"name","properties":{{"name":"urn:ogc:def:crs:EPSG::3857"}}}},"bbox":[0,0,1,1]}}"#, mixed.join(",")),
            format!(r#"{{"type":"FeatureCollection","crs":null,"features":[{}]}}"#, mixed[4]),
            wrap(&[stac("a"), stac("b")], ""),
            wrap(&[], ""),
            r#"{"type":"FeatureCollection"}"#.to_string(),
            r#"{"type":"FeatureCollection","features":null}"#.to_string(),
            feature("", &point(1.0), r#"{"a":1}"#),
            point(4.0),
            wrap(&[point(1.0)], ""),
            wrap(&[mixed[0].clone(), r#"{"type":"feature","geometry":null,"properties":{"z":1}}"#.into()], ""),
            wrap(&[feature("", "null", r#"{"big":18446744073709551615}"#)], ""),
            wrap(&[feature("", "null", r#"{"a":1}"#)], r#""extra":18446744073709551615,"#),
            wrap(&[feature("", "null", r#"{"a":-9223372036854775808,"b":9223372036854775807}"#)], ""),
            format!("{} trailing", wrap(&mixed, "")),
            format!("{}\n\n  ", wrap(&mixed, "")),
            format!("{} {}", wrap(&mixed[..1], ""), wrap(&mixed[..1], "")),
            wrap(&mixed, "").replace("\"Point\"", "\"Pont\""),
            wrap(&mixed, "")[..120].to_string(),
            r#"{"type":"FeatureCollection","features":[null]}"#.to_string(),
            r#"{"type":"FeatureCollection","features":[1,2]}"#.to_string(),
            r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"a":1},"geometry":null}"#.to_string(),
            r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"a":1}}, {"type":"Feature","properties":{"a":2.5},"geometry":null}]}"#.to_string(),
            String::new(),
            "[]".to_string(),
            r#"{"type":"FeatureCollection" "features":[]}"#.to_string(),
            format!(r#"{{"type":"FeatureCollection","features":[{} {}]}}"#, mixed[0], mixed[1]),
            format!(r#"{{"type":"FeatureCollection","features":[{},]}}"#, mixed[0]),
            format!(r#"{{"type":"FeatureCollection","features":[{}],}}"#, mixed[0]),
            format!(r#"{{"type":"FeatureCollection","features":[,{}]}}"#, mixed[0]),
            format!(r#"{{,"type":"FeatureCollection","features":[{}]}}"#, mixed[0]),
            format!("{}\u{c}", wrap(&mixed, "")),
            format!("{}\u{feff}", wrap(&mixed, "")),
            format!("{{\"type\":\"FeatureCollection\",\"features\":[{},\u{feff}{}]}}", mixed[0], mixed[1]),
            format!(r#"{{"type":"FeatureCollection","features":[{}],"features":[{}]}}"#, mixed[0], mixed[1]),
            format!(r#"{{"type":"FeatureCollection","features":[{}],"features":null}}"#, mixed[0]),
            format!(r#"{{"type":"FeatureCollection","features":null,"features":[{}]}}"#, mixed[1]),
            format!("\u{feff}\u{feff}{}", wrap(&mixed, "")),
        ];
        // Several batches of features, fields first met late and a type that widens.
        let many: Vec<String> = (0..40_000)
            .map(|i| match i {
                17_000 => feature("", &point(1.0), r#"{"i":1,"late":"x"}"#),
                30_000 => feature("", &point(2.0), r#"{"i":1.5,"s":"y"}"#),
                39_999 => feature(r#","id":"last""#, "null", r#"{"i":2}"#),
                _ => feature("", &point(i as f64), &format!(r#"{{"i":{i},"s":"x"}}"#)),
            })
            .collect();
        let mut docs = docs;
        docs.push(wrap(&many, r#""name":"many","#));
        let dir = tempfile::tempdir().unwrap();
        let mut streamed = Vec::new();
        for (k, doc) in docs.iter().enumerate() {
            let path = dir.path().join(format!("doc{k}.geojson"));
            std::fs::write(&path, doc).unwrap();
            let name = format!("doc{k}");
            let record = |open: &dyn Fn() -> Result<Layer>| {
                let ((layer, lists), geoms) = with_declared_geometry_types(|| with_list_types(open));
                let layer = layer
                    .map(|l| format!("{:?} {:?} {:?} {:?} {:?} {:?}", l.name, l.geom_type, l.crs, l.schema.fields(), l.features, l.extent));
                (layer.map_err(|e| e.to_string()), lists, geoms)
            };
            let text = doc.as_bytes();
            let text = text.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(text);
            let want = record(&|| parse_tree(text, &name));
            for got in [record(&|| parse(doc.as_bytes(), &name)), record(&|| read(path.to_str().unwrap()))] {
                assert_eq!(got, want, "document {k}: {doc:.200}");
            }
            let open = || Ok(std::fs::File::open(&path)?);
            streamed.push(matches!(crate::stream::read_geojson_collection(open, &name, || true), Ok(Some(_))));
        }
        // The collections that stream as they parse are read as streams; a document of another
        // shape, a number past the 64-bit range, a member that is no feature, an invalid or
        // truncated document, a missing or extra comma, text after the document (a form feed or a
        // byte order mark included) and a repeated `features` member are read whole.
        let expected = "TTTTTTTFFFFFFFFTFTFTFFFFTFFFFFFFFFFFFFFFT";
        assert_eq!(streamed.iter().map(|&s| if s { 'T' } else { 'F' }).collect::<String>(), expected);
    }

    /// A file rewritten in place between the two passes is not read as a mix of its documents, and
    /// leaves no field type behind.
    #[test]
    fn a_file_rewritten_in_place_between_the_passes_is_not_streamed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("doc.geojson");
        let write = |key: &str| {
            let feature = format!(r#"{{"type":"Feature","properties":{{"{key}":[1]}},"geometry":null}}"#);
            std::fs::write(&path, format!(r#"{{"type":"FeatureCollection","features":[{feature}]}}"#)).unwrap();
        };
        for rewritten in [false, true] {
            write("a");
            let file = std::fs::File::open(&path).unwrap();
            let (before, passes) = (stamp(&file), std::cell::Cell::new(0));
            let open = || {
                passes.set(passes.get() + 1);
                if rewritten && passes.get() == 2 {
                    // Longer than the steps of the file system's clock.
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    write("b");
                }
                Ok(std::fs::File::open(&path)?)
            };
            let read = || crate::stream::read_geojson_collection(open, "doc", || stamp(&file) == before).unwrap();
            let (layer, lists) = with_list_types(read);
            assert_eq!((layer.is_none(), lists.is_empty()), (rewritten, rewritten));
        }
    }

    /// A file replaced while it is read gives the old layer or the new one, never the features of
    /// one with the fields of the other.
    #[test]
    fn a_file_replaced_while_it_is_read_is_one_document() {
        let dir = tempfile::tempdir().unwrap();
        let (path, next) = (dir.path().join("doc.geojson"), dir.path().join("next"));
        let write = |to: &std::path::Path, key: &str| {
            let feature = format!(r#"{{"type":"Feature","properties":{{"{key}":1}},"geometry":null}}"#);
            std::fs::write(to, format!(r#"{{"type":"FeatureCollection","features":[{}]}}"#, vec![feature; 2000].join(","))).unwrap();
        };
        write(&path, "a");
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                for key in ["b", "a"].iter().cycle() {
                    if done.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    write(&next, key);
                    std::fs::rename(&next, &path).unwrap();
                }
            });
            let mixed = (0..200).filter(|_| {
                let layer = read_collection(path.to_str().unwrap()).unwrap().unwrap();
                layer.features.iter().any(|f| f.attributes != [FieldValue::Integer(1)])
            });
            let mixed = mixed.count();
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            assert_eq!(mixed, 0, "reads of 200 that mix the two documents");
        });
    }

    #[test]
    fn retained_unresolvable_authority_is_not_a_writable_crs_name() {
        let mut layer = Layer::new("points");
        SpatialRef::from_wkt(
            r#"LOCAL_CS["Astra Minas Grid",LOCAL_DATUM["Astra Minas",32767],UNIT["metre",1],AXIS["X",NORTH],AXIS["Y",WEST],AUTHORITY["EPSG","5800"]]"#,
        )
        .apply_to_layer(&mut layer);
        assert_eq!(SpatialRef::from_layer(&layer).epsg, Some(5800));
        assert!(matches!(GeoJsonOptions::default().crs_name(&layer), Err(Error::Unsupported(message)) if message.contains("cannot name")));
    }

    #[test]
    fn custom_wkt2_with_nested_epsg_ids_is_not_a_writable_crs_name() {
        // Exact WKT 2 pyproj emits for a custom Transverse Mercator CRS: its inner PARAMETER nodes
        // carry EPSG parameter codes (8801-8807) that collide with EPSG compound CRS codes, and a
        // custom Albers CRS carries 9822 / 8826 which collide with 2D projected CRS codes.
        let custom_tmerc = concat!(
            r#"PROJCRS["custom TM",BASEGEOGCRS["WGS 84",DATUM["World Geodetic System 1984","#,
            r#"ELLIPSOID["WGS 84",6378137,298.257223563,LENGTHUNIT["metre",1,ID["EPSG",9001]]]],"#,
            r#"PRIMEM["Greenwich",0,ANGLEUNIT["degree",0.0174532925199433]]],"#,
            r#"CONVERSION["unknown",METHOD["Transverse Mercator",ID["EPSG",9807]],"#,
            r#"PARAMETER["Latitude of natural origin",0,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8801]],"#,
            r#"PARAMETER["Longitude of natural origin",-93.5,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8802]],"#,
            r#"PARAMETER["Scale factor at natural origin",1,SCALEUNIT["unity",1],ID["EPSG",8805]],"#,
            r#"PARAMETER["False easting",0,LENGTHUNIT["metre",1],ID["EPSG",8806]],"#,
            r#"PARAMETER["False northing",0,LENGTHUNIT["metre",1],ID["EPSG",8807]]],"#,
            r#"CS[Cartesian,2],AXIS["(E)",east,ORDER[1],LENGTHUNIT["metre",1]],AXIS["(N)",north,ORDER[2],LENGTHUNIT["metre",1]]]"#,
        );
        let custom_albers = concat!(
            r#"PROJCRS["custom Albers",BASEGEOGCRS["WGS 84",DATUM["World Geodetic System 1984","#,
            r#"ELLIPSOID["WGS 84",6378137,298.257223563,LENGTHUNIT["metre",1]]],"#,
            r#"PRIMEM["Greenwich",0,ANGLEUNIT["degree",0.0174532925199433]]],"#,
            r#"CONVERSION["unknown",METHOD["Albers Equal Area",ID["EPSG",9822]],"#,
            r#"PARAMETER["Latitude of false origin",37.5,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8821]],"#,
            r#"PARAMETER["Longitude of false origin",-96.5,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8822]],"#,
            r#"PARAMETER["Latitude of 1st standard parallel",29.5,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8823]],"#,
            r#"PARAMETER["Latitude of 2nd standard parallel",45.5,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8824]],"#,
            r#"PARAMETER["Easting at false origin",0,LENGTHUNIT["metre",1],ID["EPSG",8826]]],"#,
            r#"CS[Cartesian,2],AXIS["(E)",east,ORDER[1],LENGTHUNIT["metre",1]],AXIS["(N)",north,ORDER[2],LENGTHUNIT["metre",1]]]"#,
        );
        for wkt in [custom_tmerc, custom_albers] {
            let mut layer = Layer::new("points");
            SpatialRef::parse_literal(wkt).unwrap().apply_to_layer(&mut layer);
            assert_eq!(super::super::trusted_epsg(&layer), None, "{wkt}");
            assert_eq!(super::super::naming_epsg(&layer), None, "{wkt}");
            assert!(
                matches!(GeoJsonOptions::default().crs_name(&layer), Err(Error::Unsupported(message)) if message.contains("cannot name")),
                "{wkt}: {:?}",
                GeoJsonOptions::default().crs_name(&layer)
            );
        }
    }

    /// Field types folded in feature order are the same whether the features are scanned whole
    /// or in consecutive parts merged in order, as the streaming reader scans them in parallel.
    #[test]
    fn field_types_of_parts_merged_in_order_are_the_whole_scans() {
        let values = [
            json!(null),
            json!(true),
            json!(1),
            json!(1.5),
            json!("2020-01-01"),
            json!("2020-01-01T10:20:30"),
            json!("10:20:30"),
            json!("x"),
            json!({}),
        ];
        let field_types = |scan: &SchemaScan| scan.layer("f", None).schema.fields().iter().map(|f| f.field_type).collect::<Vec<_>>();
        let raw = |v: &Value| json!({"type": "Feature", "properties": {"d": v}, "geometry": null}).to_string().into_bytes();
        // Every sequence of up to four values, split into three consecutive parts every way.
        let mut seqs: Vec<Vec<&Value>> = vec![Vec::new()];
        for _ in 0..4 {
            seqs = seqs.iter().flat_map(|s| values.iter().map(move |v| [s.clone(), vec![v]].concat())).collect();
            for s in &seqs {
                let mut whole = SchemaScan::default();
                s.iter().for_each(|v| whole.observe_raw(&raw(v)).unwrap());
                for a in 0..=s.len() {
                    for b in a..=s.len() {
                        let mut scan = SchemaScan::default();
                        for part in [&s[..a], &s[a..b], &s[b..]] {
                            let mut p = scan.empty_like();
                            part.iter().for_each(|v| p.observe_raw(&raw(v)).unwrap());
                            scan.merge(p);
                        }
                        assert_eq!(field_types(&scan), field_types(&whole), "{s:?} split at {a}, {b}");
                    }
                }
            }
        }
        // GDAL widens a date then a time to JSON, which a later string keeps; a date then a
        // string then a time make a string. Checked with GDAL 3.12.1; the first two values are
        // the `date_then_time` case of tests/data/geojson_lists, JSON in GDAL 3.13.2 too.
        let mut scan = SchemaScan::default();
        for v in ["2020-01-01", "10:20:30", "x"] {
            scan.observe_raw(&raw(&json!(v))).unwrap();
        }
        assert_eq!(field_types(&scan), [FieldType::Json]);
        let mut scan = SchemaScan::default();
        for v in ["2020-01-01", "x", "10:20:30"] {
            scan.observe_raw(&raw(&json!(v))).unwrap();
        }
        assert_eq!(field_types(&scan), [FieldType::Text]);
        // The fold's states are indexed by the kinds in declaration order.
        assert_eq!(KindFold::KINDS.map(|k| k as usize), [0, 1, 2, 3, 4, 5, 6, 7]);
    }

    /// GDAL's declared geometry type depends on the object, not its sequence position.
    #[test]
    fn root_geometry_type_is_independent_of_record_position() {
        let empty = br#"{"type":"Feature","properties":{},"geometry":null}"#;
        for (raw, expected) in [
            (
                r#"{"type":"GeometryCollection","geometries":[{"type":"Point","coordinates":[1,2]},{"type":"Point","coordinates":[1,2,3]}]}"#,
                "GeometryCollection",
            ),
            (r#"{"coordinates":[1,2]}"#, "Unknown"),
            (r#"{"type":"other","coordinates":[1,2]}"#, "Unknown"),
            (r#"{"type":"Point","coordinates":[]}"#, "Point"),
        ] {
            for before in 0..3 {
                let mut scan = SchemaScan::default();
                for _ in 0..before {
                    scan.observe_raw(empty).unwrap();
                }
                scan.observe_raw(raw.as_bytes()).unwrap();
                assert_eq!(scan.geom.name(), expected, "record {before}: {raw}");
            }
        }
    }

    use super::*;

    #[test]
    fn id_field_is_written_as_each_features_id_as_gdal_writes_it() {
        let mixed = r#"{"type":"FeatureCollection","features":[
            {"type":"Feature","id":"pole-17","properties":{"name":"a"},"geometry":{"type":"Point","coordinates":[30,-2]}},
            {"type":"Feature","id":42,"properties":{"name":"b"},"geometry":{"type":"Point","coordinates":[30.1,-2]}},
            {"type":"Feature","id":3.5,"properties":{"name":"c"},"geometry":{"type":"Point","coordinates":[30.2,-2]}},
            {"type":"Feature","properties":{"name":"d"},"geometry":{"type":"Point","coordinates":[30.3,-2]}}]}"#;
        let typed = r#"{"type":"FeatureCollection","features":[
            {"type":"Feature","properties":{"num":5,"real":2.5,"flag":true},"geometry":{"type":"Point","coordinates":[30,-2]}},
            {"type":"Feature","properties":{"num":null,"real":null,"flag":false},"geometry":{"type":"Point","coordinates":[30.1,-2]}},
            {"type":"Feature","properties":{"num":12,"real":-7.25,"flag":null},"geometry":{"type":"Point","coordinates":[30.2,-2]}}]}"#;
        // The `id` members GDAL 3.12.2 writes, to GeoJSON and GeoJSONSeq, with
        // -lco ID_FIELD=<field> -lco ID_TYPE=<type>.
        let cases = [
            (mixed, "id", "AUTO", r#"["pole-17","42","3.5",""]"#),
            (mixed, "id", "String", r#"["pole-17","42","3.5",""]"#),
            (mixed, "id", "Integer", "[0,42,3,0]"),
            (typed, "num", "AUTO", "[5,0,12]"),
            (typed, "num", "String", r#"["5","","12"]"#),
            (typed, "num", "Integer", "[5,0,12]"),
            (typed, "real", "AUTO", r#"["2.5","","-7.25"]"#),
            (typed, "real", "String", r#"["2.5","","-7.25"]"#),
            (typed, "real", "Integer", "[2,0,-7]"),
            (typed, "flag", "AUTO", "[1,0,0]"),
            (typed, "flag", "String", r#"["1","0",""]"#),
            (typed, "flag", "Integer", "[1,0,0]"),
        ];
        for (source, field, id_type, ids) in cases {
            let layer = parse(source.as_bytes(), "l").unwrap();
            let mut options = GeoJsonOptions::default();
            assert!(options.set("ID_FIELD", field).unwrap() && options.set("id_type", id_type).unwrap());
            let expected: Value = serde_json::from_str(ids).unwrap();
            let seq = to_seq_string(&layer, &options).unwrap();
            let seq = format!("{{\"features\":[{}]}}", seq.trim_end().replace('\n', ","));
            for text in [to_string(&layer, &options).unwrap(), seq] {
                let doc: Value = serde_json::from_str(&text).unwrap();
                let features = doc["features"].as_array().unwrap();
                let got = Value::Array(features.iter().map(|f| f["id"].clone()).collect());
                assert_eq!(got, expected, "{field} {id_type}");
                assert!(features.iter().all(|f| f["properties"].get(field).is_none()), "{field} {id_type}");
            }
        }
        // The member follows `type`, as GDAL writes it; a field the layer lacks writes no `id`.
        let layer = parse(mixed.as_bytes(), "l").unwrap();
        let [with_id, without] = ["id", "nope"].map(|field| {
            let options = GeoJsonOptions { id_field: Some(field.into()), ..Default::default() };
            to_string(&layer, &options).unwrap()
        });
        let first = |text: &str| serde_json::from_str::<Value>(text).unwrap()["features"][0].clone();
        assert_eq!((&first(&with_id)["id"], &first(&with_id)["properties"]), (&json!("pole-17"), &json!({"name": "a"})));
        assert_eq!((first(&without).get("id"), &first(&without)["properties"]), (None, &json!({"id": "pole-17", "name": "a"})));
        if cfg!(feature = "json-order") {
            assert!(with_id.contains(r#"{"type":"Feature","id":"pole-17","properties":{"name":"a"}"#));
            assert!(without.contains(r#"{"type":"Feature","properties":{"id":"pole-17","name":"a"}"#));
        }
        assert!(GeoJsonOptions::default().set("ID_TYPE", "Float").is_err());
    }

    #[test]
    fn atoi_reads_text_ids_as_c_does() {
        assert_eq!(atoi("42"), 42);
        assert_eq!(atoi(" \t\n\x0B\x0C\r-7x"), -7);
        assert_eq!(atoi("\u{a0}42"), 0);
        assert_eq!(atoi("+"), 0);
        assert_eq!(atoi("x1"), 0);
        assert_eq!(atoi("-9223372036854775808"), i64::MIN);
        assert_eq!(atoi("-99999999999999999999"), i64::MIN);
        assert_eq!(atoi("9223372036854775807"), i64::MAX);
        assert_eq!(atoi("9223372036854775808"), i64::MAX);
    }

    #[test]
    fn reads_long_multibyte_text() {
        // Byte 10 of these names falls inside a character; the date check must not slice there (#159).
        let text = r#"{"type":"FeatureCollection","features":[
            {"type":"Feature","properties":{"name":"東京都千代田区"},"geometry":{"type":"Point","coordinates":[139.7,35.7]}},
            {"type":"Feature","properties":{"name":"2020-01-0千代田区一丁目"},"geometry":null}]}"#;
        let l = parse(text.as_bytes(), "file").unwrap();
        assert_eq!(l.schema.fields()[0].field_type, FieldType::Text);
        assert_eq!(l.features[0].attributes[0], FieldValue::Text("東京都千代田区".into()));
    }

    #[test]
    fn reads_like_gdal() {
        let text = r#"{"type":"FeatureCollection","name":"places","crs":{"type":"name","properties":{"name":"urn:ogc:def:crs:EPSG::32633"}},
            "features":[
            {"type":"Feature","id":"a","properties":{"name":"Côte d'Ivoire","n":3.0,"k":1,"when":"2020-01-02","tags":[1,2]},"geometry":{"type":"Point","coordinates":[500000,10]}},
            {"type":"Feature","id":"b","properties":{"name":null,"n":2,"k":2,"when":"2020-01-03T10:00:00Z","flag":true},"geometry":null}]}"#;
        let l = parse(text.as_bytes(), "file").unwrap();
        assert_eq!((l.name.as_str(), l.crs_epsg()), ("places", Some(32633)));
        let mut got: Vec<(&str, FieldType)> = l.schema.fields().iter().map(|f| (f.name.as_str(), f.field_type)).collect();
        let mut expected = [
            ("id", FieldType::Text),
            ("name", FieldType::Text),
            ("n", FieldType::Float),
            ("k", FieldType::Integer),
            ("when", FieldType::DateTime),
            ("tags", FieldType::Json),
            ("flag", FieldType::Boolean),
        ];
        if !cfg!(feature = "json-order") {
            got.sort_by_key(|(name, _)| *name);
            expected.sort_by_key(|(name, _)| *name);
        }
        assert_eq!(got, expected);
        fn attr<'a>(layer: &'a Layer, feat: usize, name: &str) -> &'a FieldValue {
            &layer.features[feat].attributes[layer.schema.field_index(name).unwrap()]
        }
        assert_eq!(attr(&l, 0, "name"), &FieldValue::Text("Côte d'Ivoire".into()));
        assert_eq!(attr(&l, 0, "n"), &FieldValue::Float(3.0));

        // GDAL's default keeps the coordinates and names the CRS.
        let out = to_string(&l, &GeoJsonOptions::default()).unwrap();
        assert!(out.contains("urn:ogc:def:crs:EPSG::32633"), "{out}");
        let back = parse(out.as_bytes(), "file").unwrap();
        assert_eq!(back.crs_epsg(), Some(32633));
        assert_eq!(back.features[0].geometry, Some(Geometry::point(500000.0, 10.0)));
        if cfg!(feature = "json-order") {
            assert_eq!(back.features[0].attributes, l.features[0].attributes);
        } else {
            assert_eq!(back.schema.fields().len(), l.schema.fields().len());
            for field in l.schema.fields() {
                assert_eq!(attr(&back, 0, &field.name), attr(&l, 0, &field.name));
            }
        }
        // RFC 7946: WGS 84.
        let out = to_string(&l, &GeoJsonOptions { rfc7946: true, ..Default::default() }).unwrap();
        let back = parse(out.as_bytes(), "file").unwrap();
        assert!(!out.contains("\"crs\""));
        let Some(Geometry::Point(c)) = &back.features[0].geometry else { panic!("no point") };
        assert!((c.x - 15.0).abs() < 1e-6, "{}", c.x);
    }

    #[test]
    fn named_authorities_survive_geojson_without_reprojection() {
        let mut layer =
            parse(br#"{"type":"Feature","properties":{"id":1},"geometry":{"type":"Point","coordinates":[12,34]}}"#, "points").unwrap();
        for (authority, code) in [("EPSG", 32615), ("ESRI", 102003), ("ESRI", 102100), ("IAU_2015", 49900)] {
            SpatialRef::parse(&format!("{authority}:{code}")).unwrap().apply_to_layer(&mut layer);
            let text = to_string(&layer, &Default::default()).unwrap();
            let doc: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(doc["crs"]["properties"]["name"], format!("urn:ogc:def:crs:{authority}::{code}"));
            let back = parse(text.as_bytes(), "back").unwrap();
            assert_eq!(SpatialRef::from_layer(&back).authority(), Some((authority, code)));
            assert_eq!(back.features[0].geometry, layer.features[0].geometry);
            assert_eq!(back.features[0].attributes, layer.features[0].attributes);
        }
    }

    #[test]
    fn a_rejected_crs_member_is_terminal_for_optional_readers() {
        let bytes = br#"{"type":"FeatureCollection","crs":{"type":"name","properties":{"name":"urn:ogc:def:crs:FOO::1"}},"features":[]}"#;
        assert!(crate::memory::open_bytes(bytes.to_vec(), "points.geojson").is_err());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("points");
        std::fs::write(&path, bytes).unwrap();
        crate::config::push_scope(std::collections::HashMap::from([("TERRIO_WBVECTOR_FALLBACK".into(), Some("YES".into()))]));
        let result = crate::open_vector(path.to_str().unwrap(), &Default::default());
        crate::config::pop_scope();
        assert!(result.is_err());
    }

    #[test]
    fn unnamed_crs_refusal_preserves_existing_files() {
        let mut layer = Layer::new("points");
        SpatialRef::parse(r#"LOCAL_CS["site grid",UNIT["metre",1]]"#).unwrap().apply_to_layer(&mut layer);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("points.geojson");
        std::fs::write(&path, b"existing contents").unwrap();
        assert!(matches!(write(&layer, path.to_str().unwrap(), &Default::default()), Err(Error::Unsupported(_))));
        assert_eq!(std::fs::read(&path).unwrap(), b"existing contents");
        assert!(matches!(
            crate::stream::FeatureWriter::create(path.to_str().unwrap(), &layer, None, &Default::default()),
            Err(Error::Unsupported(_))
        ));
        assert_eq!(std::fs::read(&path).unwrap(), b"existing contents");
    }

    /// GDAL 3.12.4 (pyogrio 0.13.0 `read_info`) on documents without a `crs` member: EPSG:4979
    /// when the layer type it infers has heights, else EPSG:4326, and that type as
    /// pyogrio names it (`geometry_type`). Measured with a 26-file GeoJSON matrix compared with
    /// GDAL, cases c01 to c25.
    const GDAL_LAYER_TYPES: &[(&str, &str, u32, &str)] = &[
        ("c01 point 3-D", r#"[{"type":"Point","coordinates":[10,20,30]}]"#, 4979, "Point Z"),
        ("c02 point 2-D", r#"[{"type":"Point","coordinates":[10,20]}]"#, 4326, "Point"),
        ("c03 2-D then 3-D", r#"[{"type":"Point","coordinates":[10,20]},{"type":"Point","coordinates":[10,20,30]}]"#, 4979, "Point Z"),
        ("c04 3-D then 2-D", r#"[{"type":"Point","coordinates":[10,20,30]},{"type":"Point","coordinates":[10,20]}]"#, 4979, "Point Z"),
        (
            "c05 mixed types, 3-D",
            r#"[{"type":"Point","coordinates":[10,20,30]},{"type":"LineString","coordinates":[[10,20,1],[11,21,2]]}]"#,
            4326,
            "Unknown",
        ),
        ("c06 first position 2-D", r#"[{"type":"LineString","coordinates":[[1,2],[3,4,5]]}]"#, 4326, "LineString"),
        ("c07 first position 3-D", r#"[{"type":"LineString","coordinates":[[1,2,3],[3,4]]}]"#, 4979, "LineString Z"),
        (
            "c08 collection, first member 3-D",
            r#"[{"type":"GeometryCollection","geometries":[{"type":"Point","coordinates":[10,20,30]},{"type":"Point","coordinates":[1,2]}]}]"#,
            4979,
            "GeometryCollection Z",
        ),
        (
            "c09 collection, first member 2-D",
            r#"[{"type":"GeometryCollection","geometries":[{"type":"Point","coordinates":[10,20]},{"type":"Point","coordinates":[10,20,30]}]}]"#,
            4326,
            "GeometryCollection",
        ),
        ("c10 type without case", r#"[{"type":"point","coordinates":[10,20,30]}]"#, 4979, "Point Z"),
        ("c11 null, then 3-D", r#"[null,{"type":"Point","coordinates":[10,20,30]}]"#, 4979, "Point Z"),
        ("c12 no geometry", r#"[null,null]"#, 4326, "Unknown"),
        ("c14 four values", r#"[{"type":"Point","coordinates":[10,20,30,40]}]"#, 4326, "Point"),
        ("c15 measures, three values", r#"[{"type":"Point","coordinates":[10,20,30],"measures":{"enabled":true}}]"#, 4326, "Point"),
        ("c16 measures, four values", r#"[{"type":"Point","coordinates":[10,20,30,40],"measures":{"enabled":true}}]"#, 4979, "Point Z"),
        (
            "c17 unknown type, then 3-D",
            r#"[{"type":"Pointy","coordinates":[1,2,3]},{"type":"Point","coordinates":[10,20,30]}]"#,
            4326,
            "Unknown",
        ),
        (
            "c21 empty coordinates, then 3-D",
            r#"[{"type":"Point","coordinates":[]},{"type":"Point","coordinates":[10,20,30]}]"#,
            4979,
            "Point Z",
        ),
        (
            "c22 multipolygon 3-D",
            r#"[{"type":"MultiPolygon","coordinates":[[[[0,0,1],[1,0,1],[1,1,1],[0,0,1]]]]}]"#,
            4979,
            "MultiPolygon Z",
        ),
        (
            "c23 2-D exterior, 3-D hole",
            r#"[{"type":"Polygon","coordinates":[[[0,0],[1,0],[1,1],[0,0]],[[0.2,0.2,5],[0.4,0.2,5],[0.4,0.4,5],[0.2,0.2,5]]]}]"#,
            4326,
            "Polygon",
        ),
        (
            "c25 mixed types, 2-D",
            r#"[{"type":"Point","coordinates":[10,20]},{"type":"LineString","coordinates":[[1,2],[3,4]]}]"#,
            4326,
            "Unknown",
        ),
    ];

    /// A FeatureCollection of features with these geometries (a JSON array), without `crs`.
    fn collection(geometries: &str) -> String {
        let gs: Vec<Value> = serde_json::from_str(geometries).unwrap();
        let features: Vec<Value> =
            gs.into_iter().enumerate().map(|(i, g)| json!({"type": "Feature", "properties": {"i": i}, "geometry": g})).collect();
        json!({"type": "FeatureCollection", "features": features}).to_string()
    }

    #[test]
    fn the_layer_type_and_the_default_crs_are_gdals() {
        for (name, geometries, epsg, declared) in GDAL_LAYER_TYPES {
            let text = collection(geometries);
            let (l, types) = with_declared_geometry_types(|| parse(text.as_bytes(), "f").unwrap());
            assert_eq!(l.crs_epsg(), Some(*epsg), "{name}: parsed whole");
            assert_eq!(types, [*declared], "{name}: parsed whole");
            // As the streaming reader scans: each feature's raw text, in parallel parts merged
            // in order (the first observed alone), then the layer.
            let doc: Value = serde_json::from_str(&text).unwrap();
            let raw: Vec<Vec<u8>> = doc["features"].as_array().unwrap().iter().map(|f| f.to_string().into_bytes()).collect();
            for split in 1..=raw.len() {
                let mut scan = SchemaScan::default();
                scan.observe_raw(&raw[0]).unwrap();
                let mut parts = [scan.empty_like(), scan.empty_like()];
                for (i, r) in raw.iter().enumerate().skip(1) {
                    parts[usize::from(i >= split)].observe_raw(r).unwrap();
                }
                for p in parts {
                    scan.merge(p);
                }
                assert_eq!(scan.geojson_layer("f", None).crs_epsg(), Some(*epsg), "{name}: streamed, split at {split}");
                assert_eq!(scan.geom.name(), *declared, "{name}: streamed, split at {split}");
            }
        }
        // Outside a call, nothing is kept; a call keeps only its own reads.
        let text = collection(r#"[{"type":"Point","coordinates":[10,20]}]"#);
        parse(text.as_bytes(), "f").unwrap();
        let ((), types) = with_declared_geometry_types(|| ());
        assert!(types.is_empty(), "{types:?}");
    }

    #[test]
    fn a_crs_member_bare_geometries_single_features_and_sequences_as_gdal() {
        // A `crs` member is kept whatever the heights (c13).
        let text = r#"{"type":"FeatureCollection","crs":{"type":"name","properties":{"name":"urn:ogc:def:crs:EPSG::32633"}},
            "features":[{"type":"Feature","properties":{},"geometry":{"type":"Point","coordinates":[500000,10,30]}}]}"#;
        let (l, types) = with_declared_geometry_types(|| parse(text.as_bytes(), "f").unwrap());
        assert_eq!((l.crs_epsg(), types), (Some(32633), vec!["Point Z".to_string()]));
        // A bare geometry: the type of the geometry GDAL reads, 3-D when any position is (c18,
        // c19, c24); a single feature, its geometry's type (c20).
        for (text, epsg, declared) in [
            (r#"{"type":"LineString","coordinates":[[1,2],[3,4,5]]}"#, 4979, "LineString Z"),
            (r#"{"type":"Point","coordinates":[10,20]}"#, 4326, "Point"),
            (
                r#"{"type":"GeometryCollection","geometries":[{"type":"Point","coordinates":[10,20]},{"type":"Point","coordinates":[10,20,30]}]}"#,
                4979,
                "GeometryCollection Z",
            ),
            (r#"{"type":"Feature","properties":{"a":1},"geometry":{"type":"Point","coordinates":[10,20,30]}}"#, 4979, "Point Z"),
        ] {
            let (l, types) = with_declared_geometry_types(|| parse(text.as_bytes(), "f").unwrap());
            assert_eq!((l.crs_epsg(), types), (Some(epsg), vec![declared.to_string()]), "{text}");
        }
        // GeoJSONSeq: WGS 84 whatever the heights, as GDAL's driver; its type as GeoJSON's (c26).
        let seq = "{\"type\":\"Feature\",\"properties\":{},\"geometry\":{\"type\":\"Point\",\"coordinates\":[10,20,30]}}\n";
        let (l, types) = with_declared_geometry_types(|| parse_seq(seq.as_bytes(), "f").unwrap());
        assert_eq!((l.crs_epsg(), types), (Some(4326), vec!["Point Z".to_string()]));
    }

    #[test]
    fn the_scan_reads_any_geometry_member_and_keeps_the_last_of_a_repeated_one() {
        // Geometries that are not objects are no geometry; a repeated member keeps its last value.
        for (raw, has_z) in [
            (r#"{"type":"Feature","properties":{},"geometry":"x"}"#, false),
            (r#"{"type":"Feature","properties":{},"geometry":[1,2,3]}"#, false),
            (r#"{"type":"Feature","properties":{},"geometry":{"type":"Point","coordinates":{"a":1}}}"#, false),
            (
                r#"{"type":"Feature","properties":{},"geometry":{"type":"Point","coordinates":[1,2]},"geometry":{"type":"Point","coordinates":[1,2,3]}}"#,
                true,
            ),
            (
                r#"{"properties":{"a":1},"type":"Feature","geometry":{"coordinates":[[[1,2,3]]],"type":"MultiLineString"},"properties":{"b":2}}"#,
                true,
            ),
        ] {
            let mut scan = SchemaScan::default();
            scan.observe_raw(b"{\"type\":\"Feature\",\"properties\":{},\"geometry\":null}").unwrap();
            scan.observe_raw(raw.as_bytes()).unwrap();
            assert_eq!(scan.geom.has_z(), has_z, "{raw}");
        }
    }

    #[test]
    fn a_document_too_large_for_memory_is_an_error() {
        // The address space for parsing is reserved first: an input whose parse cannot fit fails.
        assert!(matches!(reserve_parse_memory(usize::MAX / 4, "GeoJSON"), Err(Error::ResourceLimit(_))));
        assert!(reserve_parse_memory(1 << 20, "GeoJSON").is_ok());
    }

    #[test]
    fn types_fields_as_gdal_widens_them() {
        let text = r#"{"type":"FeatureCollection","features":[
            {"type":"Feature","properties":{"bi":true,"br":false,"is":1,"t":"10:20:30","bad":"2020-13-45","u":"2020-01-0é 10:20:30"},"geometry":null},
            {"type":"Feature","properties":{"bi":3,"br":1.5,"is":"x","t":"23:59:59","bad":"x","u":"y"},"geometry":null}]}"#;
        let l = parse(text.as_bytes(), "f").unwrap();
        let mut got: Vec<(&str, FieldType)> = l.schema.fields().iter().map(|f| (f.name.as_str(), f.field_type)).collect();
        let mut expected = [
            ("bi", FieldType::Integer),
            ("br", FieldType::Float),
            ("is", FieldType::Json),
            ("t", FieldType::Text),
            ("bad", FieldType::Text),
            ("u", FieldType::Text),
        ];
        if !cfg!(feature = "json-order") {
            got.sort_by_key(|(name, _)| *name);
            expected.sort_by_key(|(name, _)| *name);
        }
        assert_eq!(got, expected);
        let attr = |feat: usize, name: &str| &l.features[feat].attributes[l.schema.field_index(name).unwrap()];
        assert_eq!(attr(0, "bi"), &FieldValue::Integer(1));
        assert_eq!(attr(1, "br"), &FieldValue::Float(1.5));
        assert_eq!(attr(0, "is"), &FieldValue::Text("1".into()));
        assert!(
            parse(
                br#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"a":9223372036854775808},"geometry":null}]}"#,
                "f"
            )
            .is_err()
        );
    }

    #[test]
    fn collection_encoder_writes_valid_geojson_regardless_of_key_order() {
        let empty = Layer::new("empty");
        let empty_json = to_string(&empty, &GeoJsonOptions::default()).unwrap();
        let parsed: Value = serde_json::from_str(&empty_json).unwrap();
        assert_eq!(parsed["type"], "FeatureCollection");
        assert_eq!(parsed["name"], "empty");
        assert_eq!(parsed["features"].as_array().unwrap().len(), 0);

        let mut layer = Layer::new("pts");
        layer.add_field(FieldDef::new("z", FieldType::Integer));
        layer.add_field(FieldDef::new("a", FieldType::Text));
        layer
            .add_feature(Some(Geometry::Point(Coord::xy(1.0, 2.0))), &[("z", FieldValue::Integer(7)), ("a", FieldValue::Text("ok".into()))])
            .unwrap();
        let non_empty_json = to_string(&layer, &GeoJsonOptions::default()).unwrap();
        let parsed: Value = serde_json::from_str(&non_empty_json).unwrap();
        assert_eq!(parsed["type"], "FeatureCollection");
        assert_eq!(parsed["features"].as_array().unwrap().len(), 1);
        assert_eq!(parsed["features"][0]["properties"]["z"], 7);
        assert_eq!(parsed["features"][0]["properties"]["a"], "ok");
    }
}
