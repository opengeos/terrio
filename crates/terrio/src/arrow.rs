// Written to match the behavior of:
//   GDAL v3.13.3:
//     ogr/ogrsf_frmts/arrow/, ogr/ogrsf_frmts/parquet/
// No code is translated from these sources.

//! Vector layers as Apache Arrow record batches, with GeoArrow geometries, and back.
//!
//! [`layer_to_arrow`] turns a layer into a schema and record batches: the attributes as typed
//! columns (integers as `Int64`, reals as `Float64`, `Boolean`, `Utf8`, `Binary`, dates as
//! `Date32`, date-times as millisecond timestamps, JSON as `Utf8` marked `arrow.json`) and the
//! geometries in one column, as [GeoArrow](https://geoarrow.org) describes them: Well-Known Binary
//! (`geoarrow.wkb`, the default, which holds any geometry) or the native encodings
//! (`geoarrow.point`, `geoarrow.linestring`, `geoarrow.polygon` and their multi-part forms, with
//! separated or interleaved coordinates), for layers whose geometries share one type. The CRS goes
//! in the column's extension metadata as PROJJSON. [`layer_arrow_schema`] builds the schema alone,
//! and [`layer_to_arrow_batches`] yields record batches on demand.
//!
//! [`layer_from_arrow`], [`layer_from_arrow_batches`], and [`LayerDecoder`] read what other
//! libraries produce: GeoArrow columns (WKB, WKT or native, with their CRS), GDAL's `ogc.wkb`
//! columns, tables with GeoParquet `geo` metadata (as pyarrow reads GeoParquet files), and a binary
//! column named `geometry` or `wkb_geometry` without metadata. Struct columns are flattened into
//! `parent.child` fields, and lists and maps become JSON, as GDAL's Arrow and Parquet drivers do.
//!
//! [`to_ipc_stream`] and [`from_ipc`] write and read the Arrow IPC formats (streams and files).
//!
//! ```
//! use terrio::arrow::{layer_from_arrow, layer_to_arrow, ArrowWriteOptions, GeometryEncoding};
//! let mut layer = terrio::Layer::new("places").with_epsg(4326);
//! layer.add_feature(Some(terrio::Geometry::point(10.0, 50.0)), &[]).unwrap();
//! let options = ArrowWriteOptions { geometry_encoding: GeometryEncoding::GeoArrow, ..Default::default() };
//! let table = layer_to_arrow(&layer, &options)?;
//! let back = layer_from_arrow(&table.schema, &table.batches, "places")?;
//! assert_eq!(back.features[0].geometry, layer.features[0].geometry);
//! assert_eq!(back.crs_epsg(), Some(4326));
//! # Ok::<(), terrio::Error>(())
//! ```

use crate::crs::SpatialRef;
use crate::drivers::vector::datetime;
use crate::drivers::vector::geoparquet as gp;
use crate::drivers::vector::profile::LayerProfile;
use crate::ops::vector_schema::{OgrFieldSubType, OgrFieldType, OgrType};
use crate::vector::open_ring;
use crate::vector::{Coord, Feature, FieldDef, FieldType, FieldValue, Geometry, GeometryType, Layer, Ring};
use crate::{Error, Result};
use arrow_array::builder::{
    ArrayBuilder, BinaryBuilder, BooleanBuilder, Float32Builder, Float64Builder, Int16Builder, Int32Builder, Int64Builder, ListBuilder,
    StringBuilder,
};
use arrow_array::cast::AsArray;
use arrow_array::{
    Array, ArrayRef, BooleanArray, Date32Array, FixedSizeListArray, Float64Array, Int64Array, ListArray, RecordBatch, StructArray,
    TimestampMillisecondArray,
};
use arrow_schema::{DataType, Field, Fields, Schema, SchemaRef, TimeUnit};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;

pub use arrow_array;
pub use arrow_schema;

/// The field metadata key naming an Arrow extension type.
pub const EXTENSION_NAME: &str = "ARROW:extension:name";
/// The field metadata key holding an Arrow extension type's metadata.
pub const EXTENSION_METADATA: &str = "ARROW:extension:metadata";

/// How the geometry column is encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GeometryEncoding {
    /// ISO Well-Known Binary (`geoarrow.wkb`): any geometry, the most widely read.
    #[default]
    Wkb,
    /// GeoArrow's native encodings (`geoarrow.point`, `geoarrow.multipolygon`...): nested lists of
    /// coordinates. Needs geometries of one type (or of a type and its multi-part form, written
    /// as the multi-part form); geometry collections cannot be written this way.
    GeoArrow,
}

impl GeometryEncoding {
    /// Parses `wkb` or `geoarrow` (also `native`), ignoring case.
    pub fn parse(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "wkb" => Ok(Self::Wkb),
            "geoarrow" | "native" => Ok(Self::GeoArrow),
            other => Err(Error::InvalidArgument(format!("unknown geometry encoding '{other}' (wkb, geoarrow)"))),
        }
    }
}

/// How native GeoArrow coordinates are laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CoordinateLayout {
    /// A struct of `x`, `y` (and `z`, `m`) arrays.
    #[default]
    Separated,
    /// Fixed-size lists of `[x, y(, z)(, m)]`.
    Interleaved,
}

impl CoordinateLayout {
    /// Parses `separated` or `interleaved`, ignoring case.
    pub fn parse(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "separated" | "struct" => Ok(Self::Separated),
            "interleaved" => Ok(Self::Interleaved),
            other => Err(Error::InvalidArgument(format!("unknown coordinate layout '{other}' (separated, interleaved)"))),
        }
    }
}

/// Options for [`layer_to_arrow`].
#[derive(Debug, Clone)]
pub struct ArrowWriteOptions {
    /// The geometry encoding.
    pub geometry_encoding: GeometryEncoding,
    /// The coordinate layout of native encodings.
    pub coordinates: CoordinateLayout,
    /// The name of the geometry column (`geometry` by default).
    pub geometry_column: String,
    /// When set, a first `Int64` column of this name holds the feature ids.
    pub fid_column: Option<String>,
    /// The most rows in a record batch (65536 by default).
    pub batch_size: usize,
}

impl Default for ArrowWriteOptions {
    fn default() -> Self {
        Self {
            geometry_encoding: GeometryEncoding::Wkb,
            coordinates: CoordinateLayout::Separated,
            geometry_column: "geometry".into(),
            fid_column: None,
            batch_size: 65536,
        }
    }
}

/// A layer as Arrow data: a schema and the record batches that follow it.
#[derive(Debug, Clone)]
pub struct ArrowTable {
    /// The schema.
    pub schema: SchemaRef,
    /// The record batches.
    pub batches: Vec<RecordBatch>,
}

impl ArrowTable {
    /// The number of rows.
    pub fn num_rows(&self) -> usize {
        self.batches.iter().map(RecordBatch::num_rows).sum()
    }
}

fn arrow_err(e: impl std::fmt::Display) -> Error {
    Error::InvalidData(format!("Arrow: {e}"))
}

/// The GeoArrow native geometry types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Native {
    Point,
    LineString,
    Polygon,
    MultiPoint,
    MultiLineString,
    MultiPolygon,
}

impl Native {
    fn from_type(t: GeometryType) -> Option<Self> {
        Some(match t {
            GeometryType::Point => Self::Point,
            GeometryType::LineString => Self::LineString,
            GeometryType::Polygon => Self::Polygon,
            GeometryType::MultiPoint => Self::MultiPoint,
            GeometryType::MultiLineString => Self::MultiLineString,
            GeometryType::MultiPolygon => Self::MultiPolygon,
            GeometryType::GeometryCollection
            | GeometryType::CircularString
            | GeometryType::CompoundCurve
            | GeometryType::CurvePolygon
            | GeometryType::MultiCurve
            | GeometryType::MultiSurface => return None,
        })
    }

    fn from_name(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "point" => Self::Point,
            "linestring" => Self::LineString,
            "polygon" => Self::Polygon,
            "multipoint" => Self::MultiPoint,
            "multilinestring" => Self::MultiLineString,
            "multipolygon" => Self::MultiPolygon,
            _ => return None,
        })
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Point => "point",
            Self::LineString => "linestring",
            Self::Polygon => "polygon",
            Self::MultiPoint => "multipoint",
            Self::MultiLineString => "multilinestring",
            Self::MultiPolygon => "multipolygon",
        }
    }

    /// The names of the list levels, outermost first.
    fn levels(self) -> &'static [&'static str] {
        match self {
            Self::Point => &[],
            Self::LineString => &["vertices"],
            Self::Polygon => &["rings", "vertices"],
            Self::MultiPoint => &["points"],
            Self::MultiLineString => &["linestrings", "vertices"],
            Self::MultiPolygon => &["polygons", "rings", "vertices"],
        }
    }

    pub(crate) fn geometry_type(self) -> GeometryType {
        match self {
            Self::Point => GeometryType::Point,
            Self::LineString => GeometryType::LineString,
            Self::Polygon => GeometryType::Polygon,
            Self::MultiPoint => GeometryType::MultiPoint,
            Self::MultiLineString => GeometryType::MultiLineString,
            Self::MultiPolygon => GeometryType::MultiPolygon,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Writing
// ---------------------------------------------------------------------------------------------

/// The element type of an Arrow/Parquet list column matching GDAL 3.13.3 OGR list subtypes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListElement {
    Bool,
    Int16,
    Int32,
    Int64,
    Float32,
    Float64,
    Utf8,
}

/// The element type GDAL 3.13.3 gives the column of a list field; `None` when `t` is not a list.
pub(crate) fn list_element(t: OgrType) -> Option<ListElement> {
    Some(match (t.field_type, t.subtype) {
        (OgrFieldType::IntegerList, OgrFieldSubType::Boolean) => ListElement::Bool,
        (OgrFieldType::IntegerList, OgrFieldSubType::Int16) => ListElement::Int16,
        (OgrFieldType::IntegerList, _) => ListElement::Int32,
        (OgrFieldType::Integer64List, _) => ListElement::Int64,
        (OgrFieldType::RealList, OgrFieldSubType::Float32) => ListElement::Float32,
        (OgrFieldType::RealList, _) => ListElement::Float64,
        (OgrFieldType::StringList, _) => ListElement::Utf8,
        _ => return None,
    })
}

impl ListElement {
    /// The field of the elements, named `"element"` as the Parquet format requires and GDAL writes.
    pub(crate) fn field(self) -> Arc<Field> {
        let data_type = match self {
            Self::Bool => DataType::Boolean,
            Self::Int16 => DataType::Int16,
            Self::Int32 => DataType::Int32,
            Self::Int64 => DataType::Int64,
            Self::Float32 => DataType::Float32,
            Self::Float64 => DataType::Float64,
            Self::Utf8 => DataType::Utf8,
        };
        Arc::new(Field::new("element", data_type, true))
    }

    pub(crate) fn build<'a>(self, values: impl Iterator<Item = Option<&'a FieldValue>>) -> Result<ArrayRef> {
        match self {
            Self::Bool => self.build_as::<bool, BooleanBuilder>(values),
            Self::Int16 => self.build_as::<i16, Int16Builder>(values),
            Self::Int32 => self.build_as::<i32, Int32Builder>(values),
            Self::Int64 => self.build_as::<i64, Int64Builder>(values),
            Self::Float32 => self.build_as::<f32, Float32Builder>(values),
            Self::Float64 => self.build_as::<f64, Float64Builder>(values),
            Self::Utf8 => self.build_as::<String, StringBuilder>(values),
        }
    }

    fn build_as<'a, T, B>(self, values: impl Iterator<Item = Option<&'a FieldValue>>) -> Result<ArrayRef>
    where
        T: serde::de::DeserializeOwned,
        B: ArrayBuilder + Default + Extend<Option<T>>,
    {
        let mut lists = ListBuilder::new(B::default()).with_field(self.field());
        for v in values {
            let list = match v {
                None => None,
                Some(FieldValue::Text(s)) => {
                    Some(serde_json::from_str::<Vec<Option<T>>>(s).map_err(|e| Error::InvalidData(format!("arrow list: {e}")))?)
                }
                Some(v) => return Err(Error::InvalidData(format!("arrow list: a list column cannot hold {v:?}"))),
            };
            lists.append_option(list);
        }
        Ok(Arc::new(lists.finish()))
    }
}

/// How an attribute column is stored.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Kind {
    Int64,
    Float64,
    Bool,
    Utf8,
    Json,
    Binary,
    Date32,
    Timestamp { utc: bool },
}

impl Kind {
    fn data_type(self) -> DataType {
        match self {
            Kind::Int64 => DataType::Int64,
            Kind::Float64 => DataType::Float64,
            Kind::Bool => DataType::Boolean,
            Kind::Utf8 | Kind::Json => DataType::Utf8,
            Kind::Binary => DataType::Binary,
            Kind::Date32 => DataType::Date32,
            Kind::Timestamp { utc } => DataType::Timestamp(TimeUnit::Millisecond, utc.then(|| "UTC".into())),
        }
    }

    fn build(self, features: &[Feature], i: usize) -> ArrayRef {
        let values = features.iter().map(|f| f.attributes.get(i).filter(|v| !v.is_null()));
        match self {
            Kind::Int64 => Arc::new(values.map(|v| v.and_then(as_integer)).collect::<Int64Array>()),
            Kind::Float64 => Arc::new(values.map(|v| v.and_then(FieldValue::as_f64)).collect::<Float64Array>()),
            Kind::Bool => Arc::new(values.map(|v| v.and_then(FieldValue::as_bool)).collect::<BooleanArray>()),
            Kind::Binary => {
                let mut b = BinaryBuilder::new();
                for v in values {
                    b.append_option(v.and_then(FieldValue::as_blob));
                }
                Arc::new(b.finish())
            }
            Kind::Date32 => {
                Arc::new(values.map(|v| v.and_then(FieldValue::as_str).and_then(datetime::parse_date)).collect::<Date32Array>())
            }
            Kind::Timestamp { utc } => {
                let a: TimestampMillisecondArray =
                    values.map(|v| v.and_then(FieldValue::as_str).and_then(datetime::parse_datetime)).collect();
                Arc::new(if utc { a.with_timezone("UTC") } else { a })
            }
            Kind::Utf8 | Kind::Json => {
                let mut b = StringBuilder::new();
                for v in values {
                    match v {
                        None => b.append_null(),
                        Some(FieldValue::Text(s) | FieldValue::Date(s) | FieldValue::DateTime(s)) => b.append_value(s),
                        Some(FieldValue::Integer(x)) => b.append_value(x.to_string()),
                        Some(FieldValue::Float(x)) => b.append_value(x.to_string()),
                        Some(FieldValue::Boolean(x)) => b.append_value(x.to_string()),
                        Some(FieldValue::Blob(x)) => b.append_value(String::from_utf8_lossy(x)),
                        Some(FieldValue::Null) => b.append_null(),
                    }
                }
                Arc::new(b.finish())
            }
        }
    }
}

/// An integer value: integers, and reals that are whole numbers.
fn as_integer(v: &FieldValue) -> Option<i64> {
    match v {
        FieldValue::Integer(x) => Some(*x),
        FieldValue::Float(x) if x.fract() == 0.0 && x.abs() < 9.2e18 => Some(*x as i64),
        FieldValue::Boolean(b) => Some(i64::from(*b)),
        FieldValue::Text(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn column_kind(profile: &LayerProfile, i: usize, t: FieldType) -> Kind {
    let p = profile.fields.get(i).cloned().unwrap_or_default();
    match t {
        FieldType::Integer => Kind::Int64,
        FieldType::Float => Kind::Float64,
        FieldType::Boolean => Kind::Bool,
        FieldType::Blob => Kind::Binary,
        FieldType::Json => Kind::Json,
        FieldType::Date if p.all_dates => Kind::Date32,
        FieldType::DateTime if p.all_datetimes => {
            // One time zone for the whole column: UTC when every value has an offset, local
            // (none) when none has; text otherwise.
            match p.with_offset {
                0 => Kind::Timestamp { utc: false },
                n if n == p.non_null => Kind::Timestamp { utc: true },
                _ => Kind::Utf8,
            }
        }
        _ => Kind::Utf8,
    }
}

fn crs_metadata_for(srs: &SpatialRef, epsg: Option<u32>) -> serde_json::Value {
    if srs.is_unknown() {
        return json!({});
    }
    let wkt = match epsg.and_then(|c| SpatialRef::from_epsg(c).ok()) {
        Some(s) => crate::drivers::wkt::gdal_wkt(&s),
        None => srs.to_file_wkt(),
    };
    // An ESRI CRS keeps its ESRI code, as PROJ identifies it.
    let esri = srs.esri.filter(|_| epsg.is_none());
    match wkt.as_deref().and_then(|w| crate::drivers::vector::projjson::from_wkt1(w, epsg)) {
        Some(mut projjson) => {
            if let Some(code) = esri {
                projjson["id"] = json!({"authority": "ESRI", "code": code});
            }
            json!({"crs": projjson, "crs_type": "projjson"})
        }
        None => match (epsg, esri, wkt) {
            (Some(code), _, _) => json!({"crs": format!("EPSG:{code}"), "crs_type": "authority_code"}),
            (None, Some(code), _) => json!({"crs": format!("ESRI:{code}"), "crs_type": "authority_code"}),
            (None, None, Some(w)) => json!({"crs": w}),
            (None, None, None) => json!({}),
        },
    }
}

/// Encodes a [`SpatialRef`] as the JSON object stored in GeoArrow's `ARROW:extension:metadata`
/// (`{"crs": ..., "crs_type": ...}`, or `{}` when unknown).
pub fn crs_metadata_value(srs: &SpatialRef) -> serde_json::Value {
    crs_metadata_for(srs, srs.epsg)
}

/// The GeoArrow extension metadata of a layer's geometry column: its CRS as PROJJSON (or, for
/// what cannot be converted, an authority code or the WKT). `{}` for an unknown CRS.
fn crs_metadata(layer: &Layer) -> String {
    let srs = SpatialRef::from_layer(layer);
    // As GDAL's Arrow streams: the EPSG definition of the code the CRS is identified as (an ESRI
    // `.prj` included), otherwise the stored definition.
    let epsg = crate::drivers::vector::naming_epsg(layer);
    crs_metadata_for(&srs, epsg).to_string()
}

/// The native type a layer's geometries can be written as: their shared type, a mix of a type
/// and its multi-part form counting as the multi-part form.
pub(crate) fn native_type(layer: &Layer, profile: &LayerProfile) -> Result<Native> {
    native_type_of(layer, profile.features_type(), profile.no_geometry())
}

/// [`native_type`] for the type the geometries share (`None` for a mix) and whether there are none.
pub(crate) fn native_type_of(layer: &Layer, shared: Option<GeometryType>, no_geometry: bool) -> Result<Native> {
    let t = match shared {
        Some(t) => Some(t),
        None if no_geometry => layer.geom_type,
        None => {
            return Err(Error::Unsupported(format!(
                "layer '{}' mixes geometry types, which GeoArrow's native encodings cannot hold: use WKB",
                layer.name
            )));
        }
    };
    match t.map(Native::from_type) {
        Some(Some(n)) => Ok(n),
        Some(None) => Err(Error::Unsupported(format!(
            "layer '{}' holds geometry collections, which GeoArrow's native encodings cannot hold: use WKB",
            layer.name
        ))),
        None => Err(Error::Unsupported(format!("layer '{}' has no geometry type for a native GeoArrow column: use WKB", layer.name))),
    }
}

/// Coordinates being gathered for a native column.
struct CoordBuf {
    z: bool,
    m: bool,
    values: [Vec<f64>; 4],
}

impl CoordBuf {
    fn new(z: bool, m: bool) -> Self {
        Self { z, m, values: Default::default() }
    }

    fn len(&self) -> usize {
        self.values[0].len()
    }

    fn push(&mut self, c: &Coord) {
        self.values[0].push(c.x);
        self.values[1].push(c.y);
        if self.z {
            self.values[2].push(c.z.unwrap_or(f64::NAN));
        }
        if self.m {
            self.values[3].push(c.m.unwrap_or(f64::NAN));
        }
    }

    /// A closed ring: its coordinates, and the first again when the ring does not end on it.
    fn push_ring(&mut self, r: &Ring) {
        r.0.iter().for_each(|c| self.push(c));
        if let Some(first) = r.0.first()
            && (r.0.len() == 1 || crate::vector::ring_needs_closing(&r.0))
        {
            self.push(first);
        }
    }

    fn dims(&self) -> Vec<&'static str> {
        let mut d = vec!["x", "y"];
        if self.z {
            d.push("z");
        }
        if self.m {
            d.push("m");
        }
        d
    }

    fn data_type(z: bool, m: bool, layout: CoordinateLayout) -> DataType {
        let dims = Self::new(z, m).dims();
        match layout {
            CoordinateLayout::Separated => DataType::Struct(dims.iter().map(|d| Field::new(*d, DataType::Float64, false)).collect()),
            CoordinateLayout::Interleaved => {
                DataType::FixedSizeList(Arc::new(Field::new(dims.concat(), DataType::Float64, false)), dims.len() as i32)
            }
        }
    }

    fn finish(self, layout: CoordinateLayout, nulls: Option<arrow_buffer::NullBuffer>) -> Result<ArrayRef> {
        let dims = self.dims();
        let [x, y, z, m] = self.values;
        let mut columns = vec![x, y];
        if self.z {
            columns.push(z);
        }
        if self.m {
            columns.push(m);
        }
        Ok(match layout {
            CoordinateLayout::Separated => {
                let fields: Fields = dims.iter().map(|d| Field::new(*d, DataType::Float64, false)).collect();
                let arrays: Vec<ArrayRef> = columns.into_iter().map(|c| Arc::new(Float64Array::from(c)) as ArrayRef).collect();
                Arc::new(StructArray::try_new(fields, arrays, nulls).map_err(arrow_err)?)
            }
            CoordinateLayout::Interleaved => {
                let n = columns.len();
                let len = columns[0].len();
                let mut flat = Vec::with_capacity(n * len);
                for i in 0..len {
                    flat.extend(columns.iter().map(|c| c[i]));
                }
                let field = Arc::new(Field::new(dims.concat(), DataType::Float64, false));
                Arc::new(FixedSizeListArray::try_new(field, n as i32, Arc::new(Float64Array::from(flat)), nulls).map_err(arrow_err)?)
            }
        })
    }
}

/// The data type of a native geometry column.
pub(crate) fn native_data_type(kind: Native, z: bool, m: bool, layout: CoordinateLayout) -> DataType {
    let mut t = CoordBuf::data_type(z, m, layout);
    for name in kind.levels().iter().rev() {
        t = DataType::List(Arc::new(Field::new(*name, t, false)));
    }
    t
}

/// Builds a native geometry column from features.
pub(crate) fn native_column(features: &[Feature], kind: Native, z: bool, m: bool, layout: CoordinateLayout) -> Result<ArrayRef> {
    native_column_of(features.iter().map(|f| f.geometry.as_ref()), kind, z, m, layout)
}

/// Whether a polygon's exterior and interior rings all contain zero coordinates.
pub(crate) fn is_empty_polygon(exterior: &Ring, interiors: &[Ring]) -> bool {
    exterior.0.is_empty() && interiors.iter().all(|r| r.0.is_empty())
}

/// Builds a native geometry column from geometries, `None` being a null.
pub(crate) fn native_column_of<'a>(
    geometries: impl ExactSizeIterator<Item = Option<&'a Geometry>>,
    kind: Native,
    z: bool,
    m: bool,
    layout: CoordinateLayout,
) -> Result<ArrayRef> {
    let depth = kind.levels().len();
    let mut coords = CoordBuf::new(z, m);
    // Offsets of each list level, outermost first.
    let mut offsets: Vec<Vec<usize>> = vec![vec![0]; depth];
    let mut valid = Vec::with_capacity(geometries.len());
    let nan = Coord { x: f64::NAN, y: f64::NAN, z: None, m: None };
    for g in geometries {
        valid.push(g.is_some());
        let Some(g) = g else {
            if kind == Native::Point {
                coords.push(&nan);
            }
            if let Some(level) = offsets.first_mut() {
                let last = *level.last().unwrap_or(&0);
                level.push(last);
            }
            continue;
        };
        // Closes a list at `level`: its end is the current length of the next level (or of the
        // coordinates).
        fn close(offsets: &mut [Vec<usize>], coords: &CoordBuf, level: usize) {
            let end = if level + 1 < offsets.len() { offsets[level + 1].len() - 1 } else { coords.len() };
            offsets[level].push(end);
        }
        let polygon = |offsets: &mut Vec<Vec<usize>>, coords: &mut CoordBuf, e: &Ring, h: &[Ring], level: usize| {
            if !is_empty_polygon(e, h) {
                for r in std::iter::once(e).chain(h) {
                    coords.push_ring(r);
                    close(offsets, coords, level + 1);
                }
            }
            close(offsets, coords, level);
        };
        match (kind, g) {
            (Native::Point, Geometry::Point(c)) => coords.push(c),
            (Native::LineString, Geometry::LineString(cs)) | (Native::MultiPoint, Geometry::MultiPoint(cs)) => {
                cs.iter().for_each(|c| coords.push(c));
                close(&mut offsets, &coords, 0);
            }
            (Native::MultiPoint, Geometry::Point(c)) => {
                coords.push(c);
                close(&mut offsets, &coords, 0);
            }
            (Native::Polygon, Geometry::Polygon { exterior, interiors }) => polygon(&mut offsets, &mut coords, exterior, interiors, 0),
            (Native::MultiLineString, Geometry::LineString(cs)) => {
                cs.iter().for_each(|c| coords.push(c));
                close(&mut offsets, &coords, 1);
                close(&mut offsets, &coords, 0);
            }
            (Native::MultiLineString, Geometry::MultiLineString(ls)) => {
                for l in ls {
                    l.iter().for_each(|c| coords.push(c));
                    close(&mut offsets, &coords, 1);
                }
                close(&mut offsets, &coords, 0);
            }
            // Empty Polygon parts are omitted in MultiPolygon so it encodes 0 parts instead of a
            // 0-ring sub-polygon.
            (Native::MultiPolygon, Geometry::Polygon { exterior, interiors }) => {
                if !is_empty_polygon(exterior, interiors) {
                    polygon(&mut offsets, &mut coords, exterior, interiors, 1);
                }
                close(&mut offsets, &coords, 0);
            }
            (Native::MultiPolygon, Geometry::MultiPolygon(ps)) => {
                for (e, h) in ps {
                    if !is_empty_polygon(e, h) {
                        polygon(&mut offsets, &mut coords, e, h, 1);
                    }
                }
                close(&mut offsets, &coords, 0);
            }
            (k, g) => {
                return Err(Error::Unsupported(format!(
                    "a {} cannot be written in a geoarrow.{} column: use WKB",
                    g.geom_type().as_str(),
                    k.name()
                )));
            }
        }
    }
    let nulls = valid.iter().any(|v| !v).then(|| arrow_buffer::NullBuffer::from(valid));
    if depth == 0 {
        return coords.finish(layout, nulls);
    }
    // From the innermost level out: each list's items are the level below (or the coordinates).
    let mut child = coords.finish(layout, None)?;
    for (level, name) in kind.levels().iter().enumerate().rev() {
        let offs: Vec<i32> = offsets[level]
            .iter()
            .map(|&o| i32::try_from(o).map_err(|_| Error::Unsupported("too many coordinates for one Arrow batch".into())))
            .collect::<Result<_>>()?;
        let field = Arc::new(Field::new(*name, child.data_type().clone(), false));
        let list_nulls = if level == 0 { nulls.clone() } else { None };
        child = Arc::new(ListArray::try_new(field, arrow_buffer::OffsetBuffer::new(offs.into()), child, list_nulls).map_err(arrow_err)?);
    }
    Ok(child)
}

fn encoder_for(layer: &Layer, options: &ArrowWriteOptions) -> Result<ArrowEncoder> {
    let profile = if ArrowEncoder::needs_profile(layer, options) { LayerProfile::of(layer) } else { LayerProfile::new(layer) };
    ArrowEncoder::new(layer, &profile, options)
}

/// Returns the Arrow schema for `layer` without encoding any record batches.
///
/// When [`ArrowEncoder::needs_profile`] is false (WKB geometry with no date or date-time fields),
/// this runs in `O(fields)` time without scanning `layer.features`.
pub fn layer_arrow_schema(layer: &Layer, options: &ArrowWriteOptions) -> Result<SchemaRef> {
    Ok(encoder_for(layer, options)?.schema())
}

/// Streaming iterator that encodes a [`Layer`] into Arrow [`RecordBatch`]es on demand.
///
/// Batches are encoded lazily as they are pulled. When [`ArrowEncoder::needs_profile`] is true
/// (native geometry encodings or date/date-time fields), construction scans `layer.features` once
/// upfront to determine the schema before yielding the first batch.
pub struct LayerBatches<L = Arc<Layer>> {
    layer: L,
    encoder: ArrowEncoder,
    batch_size: usize,
    offset: usize,
    emitted_empty: bool,
    failed: bool,
}

impl<L> std::fmt::Debug for LayerBatches<L> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LayerBatches")
            .field("schema", &self.encoder.schema())
            .field("batch_size", &self.batch_size)
            .field("offset", &self.offset)
            .field("failed", &self.failed)
            .finish()
    }
}

impl<L: std::borrow::Borrow<Layer>> LayerBatches<L> {
    /// Returns the Arrow schema shared by all yielded record batches.
    pub fn schema(&self) -> SchemaRef {
        self.encoder.schema()
    }

    /// Encodes and returns the next record batch, or `Ok(None)` when exhausted.
    pub fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
        if self.failed {
            return Ok(None);
        }
        let features = &self.layer.borrow().features;
        if features.is_empty() {
            if self.emitted_empty {
                return Ok(None);
            }
            self.emitted_empty = true;
            return match self.encoder.encode(&[]) {
                Ok(batch) => Ok(Some(batch)),
                Err(e) => {
                    self.failed = true;
                    Err(e)
                }
            };
        }
        if self.offset >= features.len() {
            return Ok(None);
        }
        let end = self.offset.saturating_add(self.batch_size).min(features.len());
        let chunk = &features[self.offset..end];
        self.offset = end;
        match self.encoder.encode(chunk) {
            Ok(batch) => Ok(Some(batch)),
            Err(e) => {
                self.failed = true;
                Err(e)
            }
        }
    }
}

impl<L: std::borrow::Borrow<Layer>> Iterator for LayerBatches<L> {
    type Item = std::result::Result<RecordBatch, arrow_schema::ArrowError>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.next_batch() {
            Ok(Some(batch)) => Some(Ok(batch)),
            Ok(None) => None,
            Err(e) => Some(Err(arrow_schema::ArrowError::ExternalError(Box::new(e)))),
        }
    }
}

impl<L: std::borrow::Borrow<Layer>> arrow_array::RecordBatchReader for LayerBatches<L> {
    fn schema(&self) -> SchemaRef {
        self.encoder.schema()
    }
}

/// Returns an on-demand streaming batch encoder for `layer`.
///
/// Record batches are encoded lazily on each step. When [`ArrowEncoder::needs_profile`] is true
/// (native geometry encodings or date/date-time fields), `layer.features` is scanned once upfront
/// to derive the shared schema.
pub fn layer_to_arrow_batches<L: std::borrow::Borrow<Layer>>(layer: L, options: &ArrowWriteOptions) -> Result<LayerBatches<L>> {
    let encoder = encoder_for(layer.borrow(), options)?;
    Ok(LayerBatches { layer, encoder, batch_size: options.batch_size.max(1), offset: 0, emitted_empty: false, failed: false })
}

/// Converts a layer to an Arrow schema and record batches.
pub fn layer_to_arrow(layer: &Layer, options: &ArrowWriteOptions) -> Result<ArrowTable> {
    let mut iter = layer_to_arrow_batches(layer, options)?;
    let schema = iter.schema();
    let mut batches = Vec::new();
    while let Some(batch) = iter.next_batch()? {
        batches.push(batch);
    }
    Ok(ArrowTable { schema, batches })
}

/// Encodes the features of a layer as record batches of one schema, chunk by chunk: the column
/// types depend on the values (dates that parse, time zones, the geometry type of native
/// encodings), which a [`LayerProfile`] of all the features gives.
pub struct ArrowEncoder {
    kinds: Vec<Kind>,
    native: Option<(Native, bool, bool)>,
    schema: SchemaRef,
    options: ArrowWriteOptions,
}

impl ArrowEncoder {
    /// An encoder for the features of `layer` (its fields and CRS; its features are not read),
    /// which `profile` describes.
    pub fn new(layer: &Layer, profile: &LayerProfile, options: &ArrowWriteOptions) -> Result<Self> {
        let fields = layer.schema.fields();
        let kinds: Vec<Kind> = fields.iter().enumerate().map(|(i, f)| column_kind(profile, i, f.field_type)).collect();
        let mut schema_fields: Vec<Field> = Vec::new();
        if let Some(fid) = &options.fid_column {
            schema_fields.push(Field::new(fid, DataType::Int64, false));
        }
        for (f, k) in fields.iter().zip(&kinds) {
            let mut field = Field::new(&f.name, k.data_type(), true);
            if matches!(k, Kind::Json) {
                field = field.with_metadata(HashMap::from([(EXTENSION_NAME.to_string(), "arrow.json".to_string())]));
            }
            schema_fields.push(field);
        }
        let native = match options.geometry_encoding {
            GeometryEncoding::Wkb => None,
            GeometryEncoding::GeoArrow => Some((native_type(layer, profile)?, profile.geometry.any_z, profile.geometry.has_m)),
        };
        let (ext, geom_type) = match native {
            None => ("geoarrow.wkb".to_string(), DataType::Binary),
            Some((kind, z, m)) => (format!("geoarrow.{}", kind.name()), native_data_type(kind, z, m, options.coordinates)),
        };
        let metadata = HashMap::from([(EXTENSION_NAME.to_string(), ext), (EXTENSION_METADATA.to_string(), crs_metadata(layer))]);
        schema_fields.push(Field::new(&options.geometry_column, geom_type, true).with_metadata(metadata));
        Ok(Self { kinds, native, schema: Arc::new(Schema::new(schema_fields)), options: options.clone() })
    }

    /// Whether the schema depends on the values of the features of `layer`, so that
    /// [`ArrowEncoder::new`] needs a profile of them: layers with date or date-time fields, and
    /// native geometry encodings. Otherwise an empty profile gives the same schema.
    pub fn needs_profile(layer: &Layer, options: &ArrowWriteOptions) -> bool {
        options.geometry_encoding != GeometryEncoding::Wkb
            || layer.schema.fields().iter().any(|f| matches!(f.field_type, FieldType::Date | FieldType::DateTime))
    }

    /// The schema of the record batches.
    pub fn schema(&self) -> SchemaRef {
        self.schema.clone()
    }

    /// How each attribute column is stored.
    #[cfg(feature = "flatgeobuf")]
    pub(crate) fn kinds(&self) -> &[Kind] {
        &self.kinds
    }

    /// Whether the geometries are encoded as WKB.
    #[cfg(feature = "flatgeobuf")]
    pub(crate) fn is_wkb(&self) -> bool {
        self.native.is_none()
    }

    /// Whether a first column holds the feature ids.
    #[cfg(feature = "flatgeobuf")]
    pub(crate) fn has_fid(&self) -> bool {
        self.options.fid_column.is_some()
    }

    /// Encodes features as a record batch.
    pub fn encode(&self, chunk: &[Feature]) -> Result<RecordBatch> {
        let schema = &self.schema;
        let mut columns: Vec<ArrayRef> = Vec::with_capacity(schema.fields().len());
        if self.options.fid_column.is_some() {
            columns.push(Arc::new(chunk.iter().map(|f| Some(crate::signed_fid(f))).collect::<Int64Array>()));
        }
        columns.extend(self.kinds.iter().enumerate().map(|(i, k)| k.build(chunk, i)));
        columns.push(match self.native {
            None => {
                let mut b = BinaryBuilder::new();
                for f in chunk {
                    b.append_option(f.geometry.as_ref().map(crate::vector::to_wkb));
                }
                Arc::new(b.finish())
            }
            Some((kind, z, m)) => native_column(chunk, kind, z, m, self.options.coordinates)?,
        });
        RecordBatch::try_new(schema.clone(), columns).map_err(arrow_err)
    }
}

/// Writes a layer as an Arrow IPC stream (the `.arrows` format, `application/vnd.apache.arrow.stream`).
pub fn to_ipc_stream(layer: &Layer, options: &ArrowWriteOptions) -> Result<Vec<u8>> {
    let mut batches = layer_to_arrow_batches(layer, options)?;
    let schema = batches.schema();
    let mut out = Vec::new();
    {
        let mut w = arrow_ipc::writer::StreamWriter::try_new(&mut out, &schema).map_err(arrow_err)?;
        while let Some(b) = batches.next_batch()? {
            w.write(&b).map_err(arrow_err)?;
        }
        w.finish().map_err(arrow_err)?;
    }
    Ok(out)
}

/// Reads an Arrow IPC stream or file (Feather 2) held in memory as a layer named `name`.
pub fn from_ipc(bytes: &[u8], name: &str) -> Result<Layer> {
    let cursor = std::io::Cursor::new(bytes);
    if bytes.starts_with(b"ARROW1") {
        let r = arrow_ipc::reader::FileReader::try_new(cursor, None).map_err(arrow_err)?;
        let schema = r.schema();
        layer_from_arrow_batches(&schema, r, name)
    } else {
        let r = arrow_ipc::reader::StreamReader::try_new(cursor, None).map_err(arrow_err)?;
        let schema = r.schema();
        layer_from_arrow_batches(&schema, r, name)
    }
}

pub use crate::drivers::vector::geoparquet_arrow::{GeoParquetBatches, GeoParquetReadOptions};

/// Opens a GeoParquet file (a path, or a URL read by range requests) as a stream of the Arrow record batches it holds, read as they
/// are asked for: the attribute columns keep their Arrow types, the geometry columns their
/// encoding (tagged as GeoArrow extension types with their CRS), and the bounding-box covering
/// column is left out unless asked for. Row groups are decoded in parallel, a window at a time.
///
/// ```no_run
/// use terrio::arrow::{open_geoparquet, GeoParquetReadOptions};
/// let options = GeoParquetReadOptions { columns: Some(vec!["name".into()]), bbox: Some((5.0, 45.0, 6.0, 46.0)), ..Default::default() };
/// for batch in open_geoparquet("places.parquet", &options)? {
///     println!("{} rows", batch?.num_rows());
/// }
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn open_geoparquet(path: &str, options: &GeoParquetReadOptions) -> Result<GeoParquetBatches> {
    crate::formats::check_allowed(path, Some(crate::formats::Kind::Vector))?;
    crate::formats::check_driver_allowed("Parquet", path, crate::formats::Kind::Vector)?;
    #[cfg(remote)]
    if let Some(remote) = crate::vfs::Location::parse(path).remote() {
        let _asset_scope = crate::stac::AssetReadPolicy::enter_nested(path)?;
        // The footer, then the column chunks of the row groups, in parallel requests through the
        // block cache ahead of the windows that decode them, at most half the cache at a time.
        let (file, prefetch) = gp::open_remote_file(&remote)?;
        return GeoParquetBatches::open(file, options, Some(prefetch));
    }
    // A file in an archive is extracted, as `open_vector` reads it.
    let local = crate::vfs::resolve(path)?;
    let file = crate::drivers::vector::geoparquet::SharedFile::new(std::fs::File::open(local.as_str())?)?;
    GeoParquetBatches::open(file, options, None)
}

// ---------------------------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------------------------

/// How a geometry column is encoded.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Encoding {
    Wkb,
    Wkt,
    Native(Native),
}

/// The geometry column of a schema: its index, encoding and CRS (`None` when the metadata does
/// not say), with the other columns that are not attributes.
struct GeometryColumn {
    index: usize,
    encoding: Encoding,
    crs: Option<Value>,
    hidden: Vec<usize>,
}

/// The encoding an extension name stands for. `Err` for GeoArrow types terrio cannot read.
fn extension_encoding(name: &str) -> Option<Result<Encoding>> {
    let n = name.to_ascii_lowercase();
    match n.as_str() {
        "geoarrow.wkb" | "ogc.wkb" => Some(Ok(Encoding::Wkb)),
        "geoarrow.wkt" | "ogc.wkt" => Some(Ok(Encoding::Wkt)),
        _ => {
            let t = n.strip_prefix("geoarrow.")?;
            Some(Native::from_name(t).map(Encoding::Native).ok_or_else(|| Error::Unsupported(format!("GeoArrow type '{name}'"))))
        }
    }
}

fn find_geometry(schema: &Schema) -> Result<Option<GeometryColumn>> {
    let mut geometry: Option<GeometryColumn> = None;
    let mut hidden = Vec::new();
    for (i, f) in schema.fields().iter().enumerate() {
        let Some(ext) = f.metadata().get(EXTENSION_NAME) else { continue };
        let Some(encoding) = extension_encoding(ext) else { continue };
        hidden.push(i);
        if geometry.is_none() {
            let meta: Value = f.metadata().get(EXTENSION_METADATA).and_then(|m| serde_json::from_str(m).ok()).unwrap_or(Value::Null);
            let crs = match (&meta["crs"], meta["crs_type"].as_str()) {
                (Value::Null, _) => None,
                (Value::String(s), Some("srid")) => Some(Value::String(format!("EPSG:{s}"))),
                (c, _) => Some(c.clone()),
            };
            geometry = Some(GeometryColumn { index: i, encoding: encoding?, crs, hidden: Vec::new() });
        }
    }
    if let Some(mut g) = geometry {
        g.hidden = hidden;
        return Ok(Some(g));
    }
    // GeoParquet metadata, as pyarrow keeps it when reading a GeoParquet file.
    if let Some(geo) = schema.metadata().get("geo").and_then(|g| serde_json::from_str::<Value>(g).ok()) {
        let primary = geo["primary_column"].as_str().unwrap_or("geometry");
        if let Some(index) = schema.fields().iter().position(|f| f.name() == primary) {
            let col = &geo["columns"][primary];
            let encoding = match crate::drivers::vector::geoparquet::geo_encoding(col).as_str() {
                "wkb" => Encoding::Wkb,
                other => {
                    Encoding::Native(Native::from_name(other).ok_or_else(|| Error::Unsupported(format!("GeoParquet encoding '{other}'")))?)
                }
            };
            // In GeoParquet, a missing CRS is OGC:CRS84.
            let crs = Some(col.get("crs").cloned().unwrap_or_else(|| Value::String("EPSG:4326".into())));
            let mut hidden: Vec<usize> = geo["columns"]
                .as_object()
                .map(|c| c.keys().filter_map(|k| schema.fields().iter().position(|f| f.name() == k)).collect())
                .unwrap_or_default();
            if let Some(cov) = col["covering"]["bbox"].as_object() {
                hidden.extend(
                    cov.values().filter_map(|p| p.get(0)?.as_str()).filter_map(|c| schema.fields().iter().position(|f| f.name() == c)),
                );
            }
            return Ok(Some(GeometryColumn { index, encoding, crs, hidden }));
        }
    }
    // A binary column named as GDAL and GeoPandas name geometry columns.
    let binary = |t: &DataType| matches!(t, DataType::Binary | DataType::LargeBinary | DataType::BinaryView);
    for name in ["geometry", "geom", "wkb_geometry", "wkb"] {
        if let Some(index) = schema.fields().iter().position(|f| f.name().eq_ignore_ascii_case(name) && binary(f.data_type())) {
            return Ok(Some(GeometryColumn { index, encoding: Encoding::Wkb, crs: None, hidden: vec![index] }));
        }
    }
    Ok(None)
}

/// Native GeoArrow coordinates, read by index.
#[allow(clippy::large_enum_variant)]
enum Coords {
    Separated { x: Float64Array, y: Float64Array, z: Option<Float64Array>, m: Option<Float64Array> },
    Interleaved { values: Float64Array, n: usize, z: Option<usize>, m: Option<usize> },
}

fn doubles(a: &ArrayRef) -> Result<Float64Array> {
    a.as_primitive_opt::<arrow_array::types::Float64Type>().cloned().ok_or_else(|| arrow_err("GeoArrow coordinates must be doubles"))
}

impl Coords {
    fn new(a: &dyn Array) -> Result<Self> {
        match a.data_type() {
            DataType::Struct(fields) => {
                let s = a.as_struct();
                let col = |n: &str| fields.iter().position(|f| f.name().eq_ignore_ascii_case(n)).map(|i| doubles(s.column(i))).transpose();
                let (Some(x), Some(y)) = (col("x")?, col("y")?) else { return Err(arrow_err("GeoArrow coordinates without x and y")) };
                Ok(Self::Separated { x, y, z: col("z")?, m: col("m")? })
            }
            DataType::FixedSizeList(field, n) => {
                let l = a.as_fixed_size_list();
                let n = *n as usize;
                let dims = field.name().to_ascii_lowercase();
                // The item field names the dimensions (`xy`, `xyz`, `xym`, `xyzm`); a bare list of
                // three is `xyz`.
                let dims =
                    if dims.len() == n && dims.starts_with("xy") { dims } else { ["xy", "xyz", "xyzm"][n.clamp(2, 4) - 2].to_string() };
                if n < 2 {
                    return Err(arrow_err("GeoArrow coordinates of fewer than two dimensions"));
                }
                Ok(Self::Interleaved { values: doubles(l.values())?, n, z: dims.find('z'), m: dims.find('m') })
            }
            t => Err(arrow_err(format!("GeoArrow coordinates of type {t}"))),
        }
    }

    fn get(&self, i: usize) -> Coord {
        match self {
            Self::Separated { x, y, z, m } => {
                Coord { x: x.value(i), y: y.value(i), z: z.as_ref().map(|a| a.value(i)), m: m.as_ref().map(|a| a.value(i)) }
            }
            Self::Interleaved { values, n, z, m } => {
                let v = values.values();
                let b = i * n;
                Coord { x: v[b], y: v[b + 1], z: z.map(|k| v[b + k]), m: m.map(|k| v[b + k]) }
            }
        }
    }

    fn range(&self, r: std::ops::Range<usize>) -> Vec<Coord> {
        r.map(|i| self.get(i)).collect()
    }
}

/// A list level: its offsets (into the level below) and items.
fn list_level(a: &dyn Array) -> Result<(Vec<usize>, ArrayRef)> {
    match a.data_type() {
        DataType::List(_) => {
            let l = a.as_list::<i32>();
            Ok((l.value_offsets().iter().map(|&o| o as usize).collect(), l.values().clone()))
        }
        DataType::LargeList(_) => {
            let l = a.as_list::<i64>();
            Ok((l.value_offsets().iter().map(|&o| o as usize).collect(), l.values().clone()))
        }
        t => Err(arrow_err(format!("a GeoArrow list of type {t}"))),
    }
}

/// Decodes a native GeoArrow column.
fn native_geometries(a: &dyn Array, kind: Native) -> Result<Vec<Option<Geometry>>> {
    let n = a.len();
    let null = |i: usize| a.is_null(i);
    let out = match kind {
        Native::Point => {
            let c = Coords::new(a)?;
            (0..n)
                .map(|i| {
                    let p = c.get(i);
                    (!null(i) && !(p.x.is_nan() && p.y.is_nan())).then_some(Geometry::Point(p))
                })
                .collect()
        }
        Native::LineString | Native::MultiPoint => {
            let (o, items) = list_level(a)?;
            let c = Coords::new(items.as_ref())?;
            (0..n)
                .map(|i| {
                    (!null(i)).then(|| {
                        let cs = c.range(o[i]..o[i + 1]);
                        if kind == Native::LineString { Geometry::LineString(cs) } else { Geometry::MultiPoint(cs) }
                    })
                })
                .collect()
        }
        Native::Polygon | Native::MultiLineString => {
            let (o1, items) = list_level(a)?;
            let (o2, items) = list_level(items.as_ref())?;
            let c = Coords::new(items.as_ref())?;
            (0..n)
                .map(|i| {
                    if null(i) {
                        return None;
                    }
                    let parts: Vec<Vec<Coord>> = (o1[i]..o1[i + 1]).map(|k| c.range(o2[k]..o2[k + 1])).collect();
                    if kind == Native::MultiLineString {
                        return Some(Geometry::MultiLineString(parts));
                    }
                    let mut rings = parts.into_iter().map(open_ring);
                    let polygon = match rings.next() {
                        Some(exterior) => {
                            let interiors: Vec<Ring> = rings.collect();
                            if is_empty_polygon(&exterior, &interiors) {
                                Geometry::Polygon { exterior: Ring::default(), interiors: Vec::new() }
                            } else {
                                Geometry::Polygon { exterior, interiors }
                            }
                        }
                        None => Geometry::Polygon { exterior: Ring::default(), interiors: Vec::new() },
                    };
                    Some(polygon)
                })
                .collect()
        }
        Native::MultiPolygon => {
            let (o1, items) = list_level(a)?;
            let (o2, items) = list_level(items.as_ref())?;
            let (o3, items) = list_level(items.as_ref())?;
            let c = Coords::new(items.as_ref())?;
            (0..n)
                .map(|i| {
                    (!null(i)).then(|| {
                        let polygons = (o1[i]..o1[i + 1])
                            .filter_map(|p| {
                                let mut rings = (o2[p]..o2[p + 1]).map(|r| open_ring(c.range(o3[r]..o3[r + 1])));
                                let exterior = rings.next()?;
                                let interiors: Vec<Ring> = rings.collect();
                                (!is_empty_polygon(&exterior, &interiors)).then_some((exterior, interiors))
                            })
                            .collect();
                        Geometry::MultiPolygon(polygons)
                    })
                })
                .collect()
        }
    };
    Ok(out)
}

/// Decodes a geometry column of a batch.
fn geometries(a: &dyn Array, encoding: Encoding) -> Result<Vec<Option<Geometry>>> {
    match encoding {
        Encoding::Native(kind) => native_geometries(a, kind),
        Encoding::Wkb => Ok((0..a.len())
            .map(|i| match gp::value(a, i, FieldType::Blob) {
                FieldValue::Blob(b) => crate::drivers::vector::wkb::from_wkb(&b),
                _ => None,
            })
            .collect()),
        Encoding::Wkt => Ok((0..a.len())
            .map(|i| match gp::value(a, i, FieldType::Text) {
                FieldValue::Text(s) => crate::drivers::vector::wkt::parse(&s),
                _ => None,
            })
            .collect()),
    }
}

/// Incremental decoder that builds a [`Layer`] one Arrow [`RecordBatch`] at a time.
pub struct LayerDecoder {
    schema: SchemaRef,
    geometry: Option<GeometryColumn>,
    columns: Vec<gp::Column>,
    layer: Layer,
    fid: u64,
    types: Vec<GeometryType>,
}

impl std::fmt::Debug for LayerDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LayerDecoder")
            .field("name", &self.layer.name)
            .field("num_columns", &self.schema.fields().len())
            .field("features_decoded", &self.fid)
            .finish()
    }
}

impl LayerDecoder {
    /// Creates an incremental decoder for batches conforming to `schema`, naming the layer `name`.
    pub fn new(schema: &Schema, name: &str) -> Result<Self> {
        let geometry = find_geometry(schema)?;
        let hidden: &[usize] = geometry.as_ref().map_or(&[], |g| &g.hidden);
        let mut layer = Layer::new(name);
        let mut columns: Vec<gp::Column> = Vec::new();
        let mut definitions: Vec<FieldDef> = Vec::new();
        for (i, f) in schema.fields().iter().enumerate() {
            if hidden.contains(&i) {
                continue;
            }
            let start = definitions.len();
            gp::add_columns(&mut definitions, &mut columns, vec![i], f.name().clone(), f.data_type());
            // JSON text, as GDAL marks it.
            if f.metadata().get(EXTENSION_NAME).is_some_and(|e| e == "arrow.json") && matches!(columns.last(), Some(c) if c.path == [i]) {
                definitions[start].field_type = FieldType::Json;
                if let Some(c) = columns.last_mut() {
                    c.field_type = FieldType::Json;
                }
            }
        }
        for field in crate::drivers::vector::unique_field_defs(definitions) {
            layer.add_field(field);
        }
        Ok(Self { schema: Arc::new(schema.clone()), geometry, columns, layer, fid: 0, types: Vec::new() })
    }

    /// Decodes `batch` and appends its features to the layer under construction.
    ///
    /// Returns an error if `batch`'s column count, column names, or column data types do not match
    /// the schema passed to [`LayerDecoder::new`].
    pub fn push_batch(&mut self, batch: &RecordBatch) -> Result<()> {
        let expected_fields = self.schema.fields();
        let actual_fields = batch.schema_ref().fields();
        if actual_fields.len() != expected_fields.len() {
            return Err(arrow_err(format!("batch has {} columns, expected {}", actual_fields.len(), expected_fields.len())));
        }
        for (i, (expected, actual)) in expected_fields.iter().zip(actual_fields.iter()).enumerate() {
            if expected.name() != actual.name() || expected.data_type() != actual.data_type() {
                return Err(arrow_err(format!(
                    "batch column {i} is `{}: {}`, expected `{}: {}`",
                    actual.name(),
                    actual.data_type(),
                    expected.name(),
                    expected.data_type()
                )));
            }
        }
        let geoms = match &self.geometry {
            Some(g) => geometries(batch.column(g.index).as_ref(), g.encoding)?,
            None => vec![None; batch.num_rows()],
        };
        let arrays: Vec<gp::NestedArray> = self.columns.iter().map(|c| gp::nested(batch, &c.path)).collect();
        for (row, geometry) in geoms.into_iter().enumerate() {
            if let Some(g) = &geometry
                && !self.types.contains(&g.geom_type())
            {
                self.types.push(g.geom_type());
            }
            let attributes = self
                .columns
                .iter()
                .zip(&arrays)
                .map(|(c, a)| if a.is_parent_null(row) { FieldValue::Null } else { gp::value(a.array.as_ref(), row, c.field_type) })
                .collect();
            self.layer.push(Feature { fid: self.fid, geometry, attributes });
            self.fid += 1;
        }
        Ok(())
    }

    /// Finalizes CRS metadata and geometry type declaration, returning the decoded [`Layer`].
    pub fn finish(mut self) -> Layer {
        if let Some(g) = &self.geometry {
            if let Some(crs) = &g.crs {
                gp::apply_crs(&mut self.layer, crs);
            }
            self.layer.geom_type = match g.encoding {
                Encoding::Native(kind) => Some(kind.geometry_type()),
                _ => {
                    let names: Vec<&str> = self.types.iter().map(|t| t.as_str()).collect();
                    gp::declared_type(&names)
                }
            };
        }
        self.layer
    }
}

/// Converts a stream or iterator of Arrow record batches to a layer named `name` incrementally.
/// The features get the row numbers as ids.
///
/// Each yielded batch must match `schema`'s column count, column names, and column data types.
pub fn layer_from_arrow_batches<I, E>(schema: &Schema, batches: I, name: &str) -> Result<Layer>
where
    I: IntoIterator<Item = std::result::Result<RecordBatch, E>>,
    E: std::fmt::Display,
{
    let mut decoder = LayerDecoder::new(schema, name)?;
    for batch in batches {
        let batch = batch.map_err(arrow_err)?;
        decoder.push_batch(&batch)?;
    }
    Ok(decoder.finish())
}

/// Writes Arrow record batches as the GeoParquet file `path`, each attribute column with the type it
/// has in `schema`: through a [`Layer`], which has fewer types, a list becomes JSON text and a Float32
/// a Float64. The geometry column is found as [`layer_from_arrow`] finds it, and written as
/// `options.parquet` says. `crs` replaces the one of its metadata.
///
/// `false`, with nothing written, when a [`Layer`] ([`layer_from_arrow`]) is to be written instead: a
/// column has a type Parquet does not store as it is, or a name that is empty, repeated or that of the
/// geometry or its covering; `SORT_BY_BBOX` meets a dictionary with small keys inside a list or a
/// struct; `mode` adds to the file that is there, or that file cannot be replaced safely.
///
/// # Errors
///
/// If the output is not GeoParquet, a batch does not match `schema`, a geometry cannot be read, or the
/// file cannot be written.
pub fn write_geoparquet(
    schema: &Schema,
    batches: &[RecordBatch],
    path: &str,
    crs: Option<&SpatialRef>,
    options: &crate::VectorWriteOptions,
    mode: crate::ops::vector_filter::WriteMode,
) -> Result<bool> {
    use crate::drivers::vector::{geoparquet_stored::StoredColumns, parquet_options::ParquetGeometryEncoding};
    use crate::formats::VectorDriver;
    use crate::ops::vector_filter::{WriteMode, check_write_mode, overwrite_replaces_file};
    use crate::ops::vector_geom::{SortMethod, sorted};

    let driver = options.driver.or_else(|| VectorDriver::for_extension(path));
    if driver != Some(VectorDriver::Parquet) {
        return Err(Error::InvalidArgument("the output is not GeoParquet".into()));
    }
    crate::dataset::ensure_vector_options_apply(options, driver)?;
    check_write_mode(path, options, mode)?;
    match mode {
        WriteMode::Create => {}
        WriteMode::Overwrite if overwrite_replaces_file(path, driver) => {}
        _ => return Ok(false),
    }

    let stem = std::path::Path::new(path).file_stem().and_then(|s| s.to_str()).unwrap_or("layer");
    let mut decoder = LayerDecoder::new(schema, stem)?;
    let hidden: &[usize] = decoder.geometry.as_ref().map_or(&[], |g| &g.hidden);
    let kept: Vec<usize> = (0..schema.fields().len()).filter(|i| !hidden.contains(i)).collect();
    let mut names = std::collections::HashSet::from([options.parquet.geometry_name.clone(), String::new()]);
    names.extend(options.parquet.covering_name());
    if !kept.iter().all(|&i| names.insert(schema.field(i).name().clone())) {
        return Ok(false);
    }
    let columns = kept.iter().map(|&i| (vec![i], schema.field(i).clone().with_nullable(true))).collect();
    let Some(mut stored) = StoredColumns::new(columns) else { return Ok(false) };

    // The features have their geometry alone: the writer finds their columns by their number.
    decoder.columns = Vec::new();
    decoder.layer.schema = crate::vector::Schema::new();
    let rows = options.parquet.row_group_size.max(1);
    for batch in batches {
        if batch.num_rows() == 0 {
            decoder.push_batch(batch)?;
            continue;
        }
        for start in (0..batch.num_rows()).step_by(rows) {
            let part = batch.slice(start, rows.min(batch.num_rows() - start));
            let first = decoder.fid;
            // First, as it refuses a batch that does not match the schema.
            decoder.push_batch(&part)?;
            stored.push_rows(first, part.num_rows(), kept.iter().map(|&i| part.column(i).clone()).collect());
        }
    }
    let mut layer = decoder.finish();
    if let Some(crs) = crs {
        crs.apply_to_layer(&mut layer);
    }
    let mut features = std::mem::take(&mut layer.features);

    let mut write = options.clone();
    let mut profile = LayerProfile::new(&layer);
    if write.parquet.geometry_encoding != ParquetGeometryEncoding::Wkb {
        profile.add(&features);
    }
    if std::mem::take(&mut write.parquet.sort_by_bbox) {
        // The `geo` metadata lists the types in the order of the input.
        if write.parquet.geometry_encoding == ParquetGeometryEncoding::Wkb {
            for g in features.iter().filter_map(|f| f.geometry.as_ref()) {
                write.parquet.add_listed_type(&mut stored.type_names, g);
            }
        }
        if !stored.write_in_any_order()? {
            return Ok(false);
        }
        features = sorted(features, SortMethod::Hilbert).collect();
    }
    profile.stored = Some(stored);
    let mut features = features.into_iter().peekable();
    let next = || {
        Ok(features.peek().is_some().then(|| {
            let mut chunk = layer.clone();
            chunk.features = features.by_ref().take(rows).collect();
            chunk
        }))
    };
    #[cfg(fs)]
    let _lock = if mode == WriteMode::Create { None } else { crate::update_lock::UpdateLock::beside(path)? };
    crate::stream::write_layer(path, VectorDriver::Parquet, &layer, Some(&profile), &write, next)
}

/// Converts Arrow record batches to a layer named `name`. The features get the row numbers as
/// ids.
///
/// Every batch must match `schema`'s column count, column names, and column data types.
pub fn layer_from_arrow(schema: &Schema, batches: &[RecordBatch], name: &str) -> Result<Layer> {
    let mut decoder = LayerDecoder::new(schema, name)?;
    for batch in batches {
        decoder.push_batch(batch)?;
    }
    Ok(decoder.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Layer {
        let mut l = Layer::new("t").with_epsg(32633);
        l.add_field(FieldDef::new("n", FieldType::Integer));
        l.add_field(FieldDef::new("x", FieldType::Float));
        l.add_field(FieldDef::new("s", FieldType::Text));
        l.add_field(FieldDef::new("ok", FieldType::Boolean));
        l.add_field(FieldDef::new("d", FieldType::Date));
        l.add_field(FieldDef::new("t", FieldType::DateTime));
        l.add_field(FieldDef::new("j", FieldType::Json));
        l.add_field(FieldDef::new("b", FieldType::Blob));
        let square = |x: f64| {
            Geometry::polygon(vec![Coord::xy(x, 0.0), Coord::xy(x + 1.0, 0.0), Coord::xy(x + 1.0, 1.0), Coord::xy(x, 1.0)], vec![])
        };
        let holed = Geometry::Polygon {
            exterior: Ring::new(vec![Coord::xy(0.0, 0.0), Coord::xy(10.0, 0.0), Coord::xy(10.0, 10.0), Coord::xy(0.0, 10.0)]),
            interiors: vec![Ring::new(vec![Coord::xy(2.0, 2.0), Coord::xy(3.0, 2.0), Coord::xy(3.0, 3.0)])],
        };
        let geoms = [
            Some(square(0.0)),
            None,
            Some(holed),
            Some(Geometry::MultiPolygon(vec![(Ring::new(vec![Coord::xy(5.0, 5.0), Coord::xy(6.0, 5.0), Coord::xy(6.0, 6.0)]), vec![])])),
        ];
        for (i, g) in geoms.into_iter().enumerate() {
            l.push(Feature {
                fid: i as u64 + 1,
                geometry: g,
                attributes: vec![
                    FieldValue::Integer(i as i64 * 1_000_000_000_000),
                    if i == 1 { FieldValue::Null } else { FieldValue::Float(i as f64 / 3.0) },
                    FieldValue::Text(format!("é {i}")),
                    FieldValue::Boolean(i % 2 == 0),
                    FieldValue::Date(format!("2020-01-0{}", i + 1)),
                    FieldValue::DateTime(format!("2020-01-01T00:00:0{i}.250Z")),
                    FieldValue::Text(format!("{{\"a\": {i}}}")),
                    FieldValue::Blob(vec![i as u8, 0, 255]),
                ],
            });
        }
        l
    }

    fn round_trip(options: &ArrowWriteOptions) -> Layer {
        let l = sample();
        let table = layer_to_arrow(&l, options).unwrap();
        assert_eq!(table.num_rows(), 4);
        let back = layer_from_arrow(&table.schema, &table.batches, "t").unwrap();
        assert_eq!(back.crs_epsg(), Some(32633));
        assert_eq!(
            back.schema.fields().iter().map(|f| f.field_type).collect::<Vec<_>>(),
            l.schema.fields().iter().map(|f| f.field_type).collect::<Vec<_>>()
        );
        for (a, b) in back.features.iter().zip(&l.features) {
            assert_eq!(a.attributes, b.attributes);
        }
        back
    }

    #[test]
    fn wkb_round_trip() {
        let back = round_trip(&ArrowWriteOptions::default());
        let l = sample();
        for (a, b) in back.features.iter().zip(&l.features) {
            assert_eq!(a.geometry, b.geometry);
        }
        assert_eq!(back.geom_type, Some(GeometryType::MultiPolygon));
    }

    #[test]
    fn native_round_trips() {
        for coordinates in [CoordinateLayout::Separated, CoordinateLayout::Interleaved] {
            let back = round_trip(&ArrowWriteOptions {
                geometry_encoding: GeometryEncoding::GeoArrow,
                coordinates,
                batch_size: 3,
                ..Default::default()
            });
            assert_eq!(back.geom_type, Some(GeometryType::MultiPolygon));
            let l = sample();
            for (a, b) in back.features.iter().zip(&l.features) {
                // Polygons come back as one-part multipolygons.
                let expected = b.geometry.clone().map(|g| match g {
                    Geometry::Polygon { exterior, interiors } => Geometry::MultiPolygon(vec![(exterior, interiors)]),
                    g => g,
                });
                assert_eq!(a.geometry, expected);
            }
        }
    }

    #[test]
    fn native_points_and_lines_with_z() {
        let mut l = Layer::new("p");
        let c = |x: f64, z: Option<f64>| Coord { x, y: x * 2.0, z, m: None };
        l.push(Feature { fid: 0, geometry: Some(Geometry::LineString(vec![c(1.0, Some(5.0)), c(2.0, Some(6.0))])), attributes: vec![] });
        l.push(Feature { fid: 1, geometry: None, attributes: vec![] });
        l.push(Feature { fid: 2, geometry: Some(Geometry::LineString(vec![c(3.0, None), c(4.0, Some(1.0))])), attributes: vec![] });
        let o = ArrowWriteOptions { geometry_encoding: GeometryEncoding::GeoArrow, ..Default::default() };
        let t = layer_to_arrow(&l, &o).unwrap();
        let f = t.schema.field(0);
        assert_eq!(f.metadata()[EXTENSION_NAME], "geoarrow.linestring");
        assert_eq!(f.metadata()[EXTENSION_METADATA], "{}");
        let back = layer_from_arrow(&t.schema, &t.batches, "p").unwrap();
        assert_eq!(back.features[0].geometry, l.features[0].geometry);
        assert_eq!(back.features[1].geometry, None);
        let Some(Geometry::LineString(cs)) = &back.features[2].geometry else { panic!() };
        assert!(cs[0].z.is_some_and(f64::is_nan));
        assert_eq!(back.crs_epsg(), None);

        let mut pts = Layer::new("pts").with_epsg(4326);
        pts.push(Feature { fid: 0, geometry: Some(Geometry::point(1.0, 2.0)), attributes: vec![] });
        pts.push(Feature { fid: 1, geometry: None, attributes: vec![] });
        let o = ArrowWriteOptions { coordinates: CoordinateLayout::Interleaved, ..o };
        let t = layer_to_arrow(&pts, &o).unwrap();
        let meta: Value = serde_json::from_str(&t.schema.field(0).metadata()[EXTENSION_METADATA]).unwrap();
        assert_eq!(meta["crs_type"], "projjson");
        assert_eq!(meta["crs"]["id"]["code"], 4326);
        let back = layer_from_arrow(&t.schema, &t.batches, "pts").unwrap();
        assert_eq!(back.features[0].geometry, Some(Geometry::point(1.0, 2.0)));
        assert_eq!(back.features[1].geometry, None);
        assert_eq!(back.crs_epsg(), Some(4326));
    }

    #[test]
    fn native_refuses_mixed_types() {
        let mut l = Layer::new("m");
        l.add_feature(Some(Geometry::point(0.0, 0.0)), &[]).unwrap();
        l.add_feature(Some(Geometry::LineString(vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 1.0)])), &[]).unwrap();
        let o = ArrowWriteOptions { geometry_encoding: GeometryEncoding::GeoArrow, ..Default::default() };
        assert!(matches!(layer_to_arrow(&l, &o), Err(Error::Unsupported(_))));
        assert!(layer_to_arrow(&l, &ArrowWriteOptions::default()).is_ok());
    }

    #[test]
    fn ipc_round_trip() {
        let l = sample();
        let bytes = to_ipc_stream(&l, &ArrowWriteOptions { fid_column: Some("fid".into()), ..Default::default() }).unwrap();
        let back = from_ipc(&bytes, "t").unwrap();
        assert_eq!(back.schema.fields()[0].name, "fid");
        assert_eq!(back.features[3].attributes[0], FieldValue::Integer(4));
        assert_eq!(back.features[2].geometry, l.features[2].geometry);
    }

    #[test]
    fn reads_geoparquet_metadata_and_plain_wkb() {
        let mut meta = HashMap::new();
        meta.insert("geo".to_string(), r#"{"version":"1.1.0","primary_column":"geom","columns":{"geom":{"encoding":"WKB"}}}"#.to_string());
        let schema = Arc::new(Schema::new_with_metadata(
            vec![Field::new("geom", DataType::Binary, true), Field::new("v", DataType::Int32, true)],
            meta,
        ));
        let wkb = Geometry::point(3.0, 4.0).to_wkb();
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(arrow_array::BinaryArray::from(vec![Some(wkb.as_slice())])), Arc::new(arrow_array::Int32Array::from(vec![7]))],
        )
        .unwrap();
        let l = layer_from_arrow(&schema, std::slice::from_ref(&batch), "g").unwrap();
        assert_eq!(l.crs_epsg(), Some(4326));
        assert_eq!(l.schema.fields().len(), 1);
        assert_eq!(l.features[0].geometry, Some(Geometry::point(3.0, 4.0)));
        assert_eq!(l.features[0].attributes, [FieldValue::Integer(7)]);
        // Without metadata, a binary column named geom is still WKB, with no CRS.
        let plain = Arc::new(Schema::new(schema.fields().clone()));
        let batch = RecordBatch::try_new(plain.clone(), batch.columns().to_vec()).unwrap();
        let l = layer_from_arrow(&plain, &[batch], "g").unwrap();
        assert_eq!(l.crs_epsg(), None);
        assert_eq!(l.features[0].geometry, Some(Geometry::point(3.0, 4.0)));
    }

    #[test]
    fn arrow_wkb_handles_ewkb_srid_and_deep_nesting() {
        let schema = Arc::new(Schema::new(vec![Field::new("geom", DataType::Binary, true)]));
        // EWKB Point with SRID 4326.
        let mut ewkb = vec![1u8];
        ewkb.extend((0x2000_0001u32).to_le_bytes());
        ewkb.extend(4326u32.to_le_bytes());
        ewkb.extend(10.0f64.to_le_bytes());
        ewkb.extend(20.0f64.to_le_bytes());
        // Deeply nested GeometryCollection exceeding WKB depth guard.
        let mut nested = Vec::new();
        for _ in 0..100 {
            nested.extend([1, 7, 0, 0, 0, 1, 0, 0, 0]);
        }
        nested.extend([1, 1, 0, 0, 0]);
        nested.extend([0u8; 16]);
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(arrow_array::BinaryArray::from(vec![Some(ewkb.as_slice()), Some(nested.as_slice())]))],
        )
        .unwrap();
        let l = layer_from_arrow(&schema, &[batch], "g").unwrap();
        assert_eq!(l.features[0].geometry, Some(Geometry::point(10.0, 20.0)));
        assert_eq!(l.features[1].geometry, None);
    }

    #[test]
    fn arrow_wkb_preserves_measured_and_zm_geometries() {
        let mut layer = Layer::new("measured").with_epsg(4326);
        let geoms = vec![
            Geometry::Point(Coord { x: 1.0, y: 2.0, z: None, m: Some(7.0) }),
            Geometry::Point(Coord { x: 1.0, y: 2.0, z: Some(3.0), m: Some(7.0) }),
            Geometry::LineString(vec![Coord { x: 0.0, y: 0.0, z: None, m: Some(9.0) }, Coord { x: 1.0, y: 1.0, z: None, m: Some(8.0) }]),
            Geometry::Polygon {
                exterior: crate::vector::open_ring(vec![
                    Coord { x: 0.0, y: 0.0, z: Some(5.0), m: Some(1.0) },
                    Coord { x: 0.0, y: 1.0, z: Some(5.0), m: Some(2.0) },
                    Coord { x: 1.0, y: 0.0, z: Some(5.0), m: Some(3.0) },
                    Coord { x: 0.0, y: 0.0, z: Some(5.0), m: Some(1.0) },
                ]),
                interiors: vec![],
            },
            Geometry::MultiPoint(vec![Coord { x: 1.0, y: 2.0, z: None, m: Some(5.0) }, Coord { x: 2.0, y: 3.0, z: None, m: Some(6.0) }]),
        ];
        for g in &geoms {
            layer.add_feature(Some(g.clone()), &[]).unwrap();
        }
        let table = layer_to_arrow(&layer, &ArrowWriteOptions::default()).unwrap();
        let wkb_col = table.batches[0].column(0).as_any().downcast_ref::<arrow_array::BinaryArray>().unwrap();
        let expected_codes = [2001u32, 3001, 2002, 3003, 2004];
        for (i, expected_code) in expected_codes.into_iter().enumerate() {
            let bytes = wkb_col.value(i);
            assert_eq!(u32::from_le_bytes(bytes[1..5].try_into().unwrap()), expected_code);
        }
        let back = layer_from_arrow(&table.schema, &table.batches, "measured").unwrap();
        for (i, expected) in geoms.iter().enumerate() {
            assert_eq!(back.features[i].geometry.as_ref(), Some(expected), "feature {i}");
        }
        let ipc = to_ipc_stream(&layer, &ArrowWriteOptions::default()).unwrap();
        let from_stream = from_ipc(&ipc, "measured").unwrap();
        for (i, expected) in geoms.iter().enumerate() {
            assert_eq!(from_stream.features[i].geometry.as_ref(), Some(expected), "ipc feature {i}");
        }
    }

    #[test]
    fn arrow_import_preserves_infinite_floats_and_parent_struct_nulls() {
        let meta_fields = Fields::from(vec![Field::new("a", DataType::Int64, true)]);
        let schema = Arc::new(Schema::new(vec![
            Field::new("val", DataType::Float64, true),
            Field::new("meta", DataType::Struct(meta_fields.clone()), true),
            Field::new("geometry", DataType::Binary, true)
                .with_metadata(HashMap::from([(EXTENSION_NAME.to_string(), "geoarrow.wkb".to_string())])),
        ]));
        let wkb = crate::vector::to_wkb(&Geometry::point(1.0, 2.0));
        let struct_arr = StructArray::new(
            meta_fields,
            vec![Arc::new(Int64Array::from(vec![7, 9, 11, 13]))],
            Some(arrow_buffer::NullBuffer::from(vec![false, true, true, false])),
        );
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Float64Array::from(vec![Some(f64::INFINITY), Some(f64::NEG_INFINITY), Some(f64::NAN), None])),
                Arc::new(struct_arr),
                Arc::new(arrow_array::BinaryArray::from(vec![Some(wkb.as_slice()); 4])),
            ],
        )
        .unwrap();

        let check = |l: &Layer| {
            assert_eq!(l.features[0].attributes[0], FieldValue::Float(f64::INFINITY));
            assert_eq!(l.features[1].attributes[0], FieldValue::Float(f64::NEG_INFINITY));
            assert_eq!(l.features[2].attributes[0], FieldValue::Null);
            assert_eq!(l.features[3].attributes[0], FieldValue::Null);
            assert_eq!(l.features[0].attributes[1], FieldValue::Null);
            assert_eq!(l.features[1].attributes[1], FieldValue::Integer(9));
            assert_eq!(l.features[2].attributes[1], FieldValue::Integer(11));
            assert_eq!(l.features[3].attributes[1], FieldValue::Null);
        };

        let direct = layer_from_arrow(&schema, std::slice::from_ref(&batch), "inf_struct").unwrap();
        check(&direct);

        let mut buf = Vec::new();
        {
            let mut writer = arrow_ipc::writer::StreamWriter::try_new(&mut buf, &schema).unwrap();
            writer.write(&batch).unwrap();
            writer.finish().unwrap();
        }
        let ipc_layer = from_ipc(&buf, "inf_struct").unwrap();
        check(&ipc_layer);
    }

    #[test]
    fn empty_native_polygon_and_multipolygon_round_trip() {
        let square = Geometry::polygon(vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 0.0), Coord::xy(1.0, 1.0), Coord::xy(0.0, 1.0)], vec![]);
        let empty_poly = Geometry::polygon(vec![], vec![]);

        let mut polys = Layer::new("polys").with_epsg(4326);
        polys.push(Feature { fid: 0, geometry: Some(square.clone()), attributes: vec![] });
        polys.push(Feature { fid: 1, geometry: Some(empty_poly.clone()), attributes: vec![] });
        polys.push(Feature { fid: 2, geometry: None, attributes: vec![] });

        for coordinates in [CoordinateLayout::Separated, CoordinateLayout::Interleaved] {
            let opts = ArrowWriteOptions { geometry_encoding: GeometryEncoding::GeoArrow, coordinates, ..Default::default() };
            let table = layer_to_arrow(&polys, &opts).unwrap();
            let ring_list = table.batches[0].column(0).as_list::<i32>();
            assert!(!ring_list.is_null(1), "empty polygon should stay non-null");
            assert_eq!(ring_list.value_length(1), 0, "POLYGON EMPTY should encode 0 rings");
            assert!(ring_list.is_null(2), "null geometry should stay null");

            let back = layer_from_arrow(&table.schema, &table.batches, "polys").unwrap();
            assert_eq!(back.features[0].geometry, Some(square.clone()));
            assert_eq!(back.features[1].geometry, Some(empty_poly.clone()));
            assert_eq!(back.features[2].geometry, None);
        }

        // MultiPolygon containing empty polygon collapses empty parts cleanly.
        let mut mpolys = Layer::new("mpolys").with_epsg(4326);
        mpolys.push(Feature { fid: 0, geometry: Some(Geometry::MultiPolygon(vec![])), attributes: vec![] });
        mpolys.push(Feature {
            fid: 1,
            geometry: Some(Geometry::MultiPolygon(vec![
                (Ring::default(), vec![]),
                (Ring::new(vec![Coord::xy(0.0, 0.0), Coord::xy(2.0, 0.0), Coord::xy(2.0, 2.0)]), vec![]),
            ])),
            attributes: vec![],
        });
        mpolys.push(Feature { fid: 2, geometry: None, attributes: vec![] });
        let mtable =
            layer_to_arrow(&mpolys, &ArrowWriteOptions { geometry_encoding: GeometryEncoding::GeoArrow, ..Default::default() }).unwrap();
        let mback = layer_from_arrow(&mtable.schema, &mtable.batches, "mpolys").unwrap();
        assert_eq!(mback.features[0].geometry, Some(Geometry::MultiPolygon(vec![])));
        assert_eq!(
            mback.features[1].geometry,
            Some(Geometry::MultiPolygon(vec![(Ring::new(vec![Coord::xy(0.0, 0.0), Coord::xy(2.0, 0.0), Coord::xy(2.0, 2.0)]), vec![])]))
        );
        assert_eq!(mback.features[2].geometry, None);
    }

    #[test]
    fn schema_only_streaming_batches_and_incremental_decoder() {
        let l = sample();
        for opts in [
            ArrowWriteOptions::default(),
            ArrowWriteOptions {
                geometry_encoding: GeometryEncoding::GeoArrow,
                coordinates: CoordinateLayout::Interleaved,
                batch_size: 2,
                ..Default::default()
            },
        ] {
            let schema_only = layer_arrow_schema(&l, &opts).unwrap();
            let table = layer_to_arrow(&l, &opts).unwrap();
            assert_eq!(schema_only, table.schema);

            let mut batches = layer_to_arrow_batches(&l, &opts).unwrap();
            assert_eq!(batches.schema(), table.schema);
            let mut streamed = Vec::new();
            while let Some(b) = batches.next_batch().unwrap() {
                streamed.push(b);
            }
            assert_eq!(streamed.len(), table.batches.len());
            assert_eq!(batches.next_batch().unwrap(), None);

            let mut decoder = LayerDecoder::new(&schema_only, "streamed").unwrap();
            for b in &streamed {
                decoder.push_batch(b).unwrap();
            }
            let decoded = decoder.finish();
            assert_eq!(decoded.features.len(), l.features.len());
            assert_eq!(decoded.crs_epsg(), Some(32633));
        }

        // Empty 0-feature layer emits a single empty batch via RecordBatchReader.
        let mut empty = Layer::new("empty");
        empty.add_field(FieldDef::new("id", FieldType::Integer));
        let empty_arc = Arc::new(empty);
        let opts = ArrowWriteOptions::default();
        assert_eq!(layer_arrow_schema(&empty_arc, &opts).unwrap().fields().len(), 2);
        let stream_batches = layer_to_arrow_batches(empty_arc, &opts).unwrap();
        assert_eq!(arrow_array::RecordBatchReader::schema(&stream_batches).fields().len(), 2);
        let collected: Vec<RecordBatch> = stream_batches.collect::<std::result::Result<Vec<_>, _>>().unwrap();
        assert_eq!(collected.len(), 1);
        assert_eq!(collected[0].num_rows(), 0);

        // LayerDecoder rejects mismatched column count and mismatched column schema.
        let dec_schema = layer_arrow_schema(&l, &opts).unwrap();
        let bad_schema = Arc::new(Schema::new(vec![Field::new("only_one", DataType::Int64, true)]));
        let bad_batch = RecordBatch::try_new(bad_schema, vec![Arc::new(Int64Array::from(vec![1]))]).unwrap();
        let mut dec = LayerDecoder::new(&dec_schema, "bad").unwrap();
        assert!(dec.push_batch(&bad_batch).is_err());

        let wrong_type_fields: Vec<Field> = dec_schema
            .fields()
            .iter()
            .enumerate()
            .map(|(i, f)| if i == 0 { Field::new(f.name(), DataType::Utf8, true) } else { f.as_ref().clone() })
            .collect();
        let wrong_type_schema = Arc::new(Schema::new(wrong_type_fields));
        let wrong_cols: Vec<ArrayRef> = wrong_type_schema.fields().iter().map(|f| arrow_array::new_empty_array(f.data_type())).collect();
        let wrong_type_batch = RecordBatch::try_new(wrong_type_schema, wrong_cols).unwrap();
        assert!(dec.push_batch(&wrong_type_batch).is_err());
    }
}
