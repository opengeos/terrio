// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Written from the STAC GeoParquet specification 1.1.0:
//   https://github.com/radiantearth/stac-geoparquet-spec
// No code is translated from its implementations.

//! STAC Items as STAC GeoParquet 1.1: a row per item, its properties as columns, its times as
//! timestamps, its geometry as WKB in OGC:CRS84, and its assets and links as nested columns.

use crate::drivers::vector::geojson::parse_geometry_value;
use crate::drivers::vector::geoparquet::ColumnOrderWriter;
use crate::stac_item::instant;
use crate::{Error, Result};
#[cfg(feature = "stac-validate")]
use arrow_array::{Array, cast::AsArray, types::*};
use arrow_array::{
    ArrayRef, BinaryArray, BooleanArray, Float64Array, Int64Array, ListArray, RecordBatch, StringArray, StructArray,
    TimestampMicrosecondArray, UInt64Array,
};
use arrow_buffer::{NullBuffer, OffsetBuffer};
#[cfg(feature = "stac-validate")]
use arrow_schema::TimeUnit;
use arrow_schema::{DataType, Field, Fields, Schema};
use parquet::arrow::ArrowWriter;
use parquet::basic::Compression;
use parquet::file::metadata::KeyValue;
use parquet::file::properties::WriterProperties;
#[cfg(feature = "stac-validate")]
use serde_json::Map;
use serde_json::{Value, json};
use std::sync::Arc;

/// The columns that are not properties, in order. `type` is optional, but stac-geoparquet reads items
/// back without it when the column is left out.
const MEMBERS: [&str; 7] = ["type", "id", "stac_version", "stac_extensions", "collection", "links", "assets"];
const GEOMETRY: &str = "geometry";
const BBOX: &str = "bbox";
const PROJJSON: &str = "proj:projjson";
/// The property that is a GeoJSON geometry, which the specification has as WKB.
const PROJ_GEOMETRY: &str = "proj:geometry";
/// The common metadata that are times.
const TIMES: [&str; 8] = ["datetime", "start_datetime", "end_datetime", "created", "updated", "expires", "published", "unpublished"];

/// The type of a JSON value's column.
#[derive(Debug, Clone, PartialEq)]
enum Type {
    Null,
    Bool,
    Int,
    /// As `Int`, with one that a `Float` cannot hold.
    LongInt,
    /// Integers past those of `Int`.
    UInt,
    Float,
    Text,
    Time,
    Geometry,
    List(Box<Type>),
    Struct(Vec<(String, Type)>),
}

impl Type {
    fn of(value: &Value, path: &str, mixed: &mut Vec<String>) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Bool(_) => Self::Bool,
            Value::Number(n) if n.as_i64().is_some_and(|n| n.unsigned_abs() > 1 << 53) => Self::LongInt,
            Value::Number(n) if n.is_i64() => Self::Int,
            Value::Number(n) if n.is_u64() => Self::UInt,
            Value::Number(_) => Self::Float,
            Value::String(_) => Self::Text,
            Value::Array(values) => Self::List(Box::new(Self::all(values.iter(), path, mixed))),
            Value::Object(map) => Self::Struct(map.iter().map(|(k, v)| (k.clone(), Self::of(v, &format!("{path}.{k}"), mixed))).collect()),
        }
    }

    /// The type of a property's value.
    fn of_property(name: &str, value: &Value, mixed: &mut Vec<String>) -> Self {
        if name == PROJ_GEOMETRY && parse_geometry_value(value).is_ok() { Self::Geometry } else { Self::of(value, name, mixed) }
    }

    /// Adds the paths of the objects that have no fields in any item, which Parquet has no group for.
    fn without_fields(&self, path: &str, found: &mut Vec<String>) {
        match self {
            Self::Struct(fields) if fields.is_empty() => found.push(path.into()),
            Self::Struct(fields) => fields.iter().for_each(|(name, t)| t.without_fields(&format!("{path}.{name}"), found)),
            Self::List(inner) => inner.without_fields(path, found),
            _ => {}
        }
    }

    fn all<'a>(values: impl Iterator<Item = &'a Value>, path: &str, mixed: &mut Vec<String>) -> Self {
        values.fold(Self::Null, |t, v| {
            let other = Self::of(v, path, mixed);
            t.with(other, path, mixed)
        })
    }

    /// The type of the values of both. Those that have none in common are written as text, and
    /// `path` is added to `mixed`.
    fn with(self, other: Self, path: &str, mixed: &mut Vec<String>) -> Self {
        match (self, other) {
            (Self::Null, t) | (t, Self::Null) => t,
            (Self::Int, Self::Float) | (Self::Float, Self::Int) => Self::Float,
            (Self::Int, Self::LongInt) | (Self::LongInt, Self::Int) => Self::LongInt,
            (Self::List(a), Self::List(b)) => Self::List(Box::new(a.with(*b, path, mixed))),
            (Self::Struct(mut a), Self::Struct(b)) => {
                for (name, t) in b {
                    match a.iter_mut().find(|(n, _)| *n == name) {
                        Some((_, known)) => {
                            let path = format!("{path}.{name}");
                            *known = std::mem::replace(known, Self::Null).with(t, &path, mixed);
                        }
                        None => a.push((name, t)),
                    }
                }
                Self::Struct(a)
            }
            (a, b) if a == b => a,
            _ => {
                if !mixed.iter().any(|m| m == path) {
                    mixed.push(path.into());
                }
                Self::Text
            }
        }
    }
}

/// The column of `values`, null where they are absent or JSON null.
fn column(t: &Type, values: &[Option<&Value>]) -> ArrayRef {
    let valid = |present: fn(&Value) -> bool| NullBuffer::from_iter(values.iter().map(|v| v.is_some_and(present)));
    match t {
        Type::Null => Arc::new(StringArray::new_null(values.len())),
        Type::Bool => Arc::new(BooleanArray::from_iter(values.iter().map(|v| v.and_then(Value::as_bool)))),
        Type::Int | Type::LongInt => Arc::new(Int64Array::from_iter(values.iter().map(|v| v.and_then(Value::as_i64)))),
        Type::Float => Arc::new(Float64Array::from_iter(values.iter().map(|v| v.and_then(Value::as_f64)))),
        Type::UInt => Arc::new(UInt64Array::from_iter(values.iter().map(|v| v.and_then(Value::as_u64)))),
        Type::Struct(fields) if fields.is_empty() => column(&Type::Text, values),
        Type::Text => Arc::new(StringArray::from_iter(
            values.iter().map(|v| v.filter(|v| !v.is_null()).map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string))),
        )),
        Type::Time => {
            let micros = values.iter().map(|v| v.and_then(Value::as_str).and_then(microseconds));
            Arc::new(TimestampMicrosecondArray::from_iter(micros).with_timezone("UTC"))
        }
        Type::Geometry => {
            let wkb = values.iter().map(|v| v.and_then(|v| parse_geometry_value(v).ok()).map(|g| g.to_wkb()));
            Arc::new(BinaryArray::from_iter(wkb))
        }
        Type::List(inner) => {
            let lists = values.iter().map(|v| v.and_then(Value::as_array));
            let children: Vec<Option<&Value>> = lists.clone().flatten().flatten().map(Some).collect();
            let child = column(inner, &children);
            let field = Arc::new(Field::new("element", child.data_type().clone(), true));
            let offsets = OffsetBuffer::from_lengths(lists.map(|l| l.map_or(0, Vec::len)));
            Arc::new(ListArray::new(field, offsets, child, Some(valid(Value::is_array))))
        }
        Type::Struct(fields) => {
            let (fields, columns): (Vec<Field>, Vec<ArrayRef>) = fields
                .iter()
                .map(|(name, t)| {
                    let children: Vec<_> = values.iter().map(|v| v.and_then(|v| v.get(name))).collect();
                    let child = column(t, &children);
                    (Field::new(name, child.data_type().clone(), true), child)
                })
                .unzip();
            Arc::new(StructArray::new(fields.into(), columns, Some(valid(Value::is_object))))
        }
    }
}

/// The microseconds since the Unix epoch of a time, as [`instant`] gives its milliseconds.
fn microseconds(text: &str) -> Option<i64> {
    let ms = instant(text)?;
    let digits = text.split_once('.').map_or("", |(_, rest)| &rest[..rest.bytes().take_while(u8::is_ascii_digit).count()]);
    let after_ms = digits.get(3..).map_or(Ok(0), |rest| format!("{:0<3.3}", rest).parse::<i64>()).ok()?;
    ms.checked_mul(1000)?.checked_add(after_ms)
}

/// Refuses the names of properties that are those of an item's members, whose columns they would share.
pub(crate) fn check_property_names<'a>(names: impl IntoIterator<Item = &'a String>) -> Result<()> {
    match names.into_iter().find(|name| MEMBERS.contains(&name.as_str()) || [GEOMETRY, BBOX, "properties"].contains(&name.as_str())) {
        Some(name) => Err(Error::InvalidArgument(format!(
            "STAC GeoParquet: the property '{name}' has the name of a member of an item, which its columns cannot hold"
        ))),
        None => Ok(()),
    }
}

/// The items of a STAC GeoParquet file, whichever program wrote it. Null fields are left out, as those of
/// an item without them are null in the file, but for the `datetime` that STAC requires.
#[cfg(feature = "stac-validate")]
pub(crate) fn from_bytes(bytes: Vec<u8>) -> Result<Vec<Value>> {
    let mut items = Vec::new();
    let (schema, batches) = crate::drivers::vector::geoparquet::record_batches(bytes)?;
    if let Some(missing) = ["id", GEOMETRY, "assets"].iter().find(|name| schema.index_of(name).is_err()) {
        return Err(Error::InvalidData(format!("the Parquet file has no column '{missing}': it is not STAC GeoParquet")));
    }
    for batch in batches {
        for row in 0..batch.num_rows() {
            let (mut item, mut properties) = (Map::new(), Map::new());
            item.insert("type".into(), json!("Feature"));
            for (field, array) in schema.fields().iter().zip(batch.columns()) {
                let name = field.name().as_str();
                let value = match name {
                    GEOMETRY => geometry_value(array, row)?,
                    PROJ_GEOMETRY if matches!(array.data_type(), DataType::Binary | DataType::LargeBinary | DataType::BinaryView) => {
                        geometry_value(array, row)?
                    }
                    BBOX => bbox_value(json_value(array, row)?),
                    _ => json_value(array, row)?,
                };
                if name == GEOMETRY || (MEMBERS.contains(&name) || name == BBOX) && !value.is_null() {
                    item.insert(name.into(), value);
                } else if name == "datetime" || !value.is_null() {
                    properties.insert(name.into(), value);
                }
            }
            item.insert("properties".into(), Value::Object(properties));
            items.push(Value::Object(item));
        }
    }
    Ok(items)
}

#[cfg(feature = "stac-validate")]
fn geometry_value(array: &ArrayRef, row: usize) -> Result<Value> {
    if array.is_null(row) {
        return Ok(Value::Null);
    }
    let wkb = match array.data_type() {
        DataType::Binary => array.as_binary::<i32>().value(row),
        DataType::LargeBinary => array.as_binary::<i64>().value(row),
        DataType::BinaryView => array.as_binary_view().value(row),
        t => return Err(Error::Unsupported(format!("STAC GeoParquet: geometries as {t}, not WKB"))),
    };
    crate::drivers::vector::geojson::geometry_to_value(&crate::Geometry::from_wkb(wkb)?, &Default::default())
}

/// A bounding box's array, from its struct of `xmin`, `ymin` and so on.
#[cfg(feature = "stac-validate")]
fn bbox_value(value: Value) -> Value {
    let Value::Object(corners) = &value else { return value };
    let names = ["xmin", "ymin", "zmin", "xmax", "ymax", "zmax"];
    names.iter().filter_map(|name| corners.get(*name).cloned()).collect()
}

/// The JSON of a value, without the null members of its structs.
#[cfg(feature = "stac-validate")]
fn json_value(array: &ArrayRef, row: usize) -> Result<Value> {
    if array.is_null(row) {
        return Ok(Value::Null);
    }
    macro_rules! number {
        ($($variant:ident => $t:ident),*) => {
            match array.data_type() {
                $(DataType::$variant => return Ok(json!(array.as_primitive::<$t>().value(row))),)*
                _ => {}
            }
        };
    }
    number!(Int8 => Int8Type, Int16 => Int16Type, Int32 => Int32Type, Int64 => Int64Type, UInt8 => UInt8Type, UInt16 => UInt16Type,
        UInt32 => UInt32Type, UInt64 => UInt64Type, Float32 => Float32Type, Float64 => Float64Type);
    let list = |values: ArrayRef| (0..values.len()).map(|i| json_value(&values, i)).collect::<Result<Value>>();
    Ok(match array.data_type() {
        DataType::Null => Value::Null,
        DataType::Boolean => json!(array.as_boolean().value(row)),
        DataType::Utf8 => json!(array.as_string::<i32>().value(row)),
        DataType::LargeUtf8 => json!(array.as_string::<i64>().value(row)),
        DataType::Utf8View => json!(array.as_string_view().value(row)),
        DataType::List(_) => list(array.as_list::<i32>().value(row))?,
        DataType::LargeList(_) => list(array.as_list::<i64>().value(row))?,
        DataType::FixedSizeList(..) => list(array.as_fixed_size_list().value(row))?,
        DataType::Struct(fields) => {
            let mut map = Map::new();
            for (field, child) in fields.iter().zip(array.as_struct().columns()) {
                let value = json_value(child, row)?;
                if !value.is_null() {
                    map.insert(field.name().clone(), value);
                }
            }
            Value::Object(map)
        }
        DataType::Timestamp(unit, _) => {
            let us = match unit {
                TimeUnit::Second => array.as_primitive::<TimestampSecondType>().value(row).saturating_mul(1_000_000),
                TimeUnit::Millisecond => array.as_primitive::<TimestampMillisecondType>().value(row).saturating_mul(1000),
                TimeUnit::Microsecond => array.as_primitive::<TimestampMicrosecondType>().value(row),
                TimeUnit::Nanosecond => array.as_primitive::<TimestampNanosecondType>().value(row).div_euclid(1000),
            };
            let time = |ms: i64, utc: bool| crate::drivers::vector::datetime::format_datetime(ms, utc);
            if us % 1000 == 0 {
                json!(time(us / 1000, true))
            } else {
                json!(format!("{}.{:06}Z", time(us.div_euclid(1_000_000) * 1000, false), us.rem_euclid(1_000_000)))
            }
        }
        t => return Err(Error::Unsupported(format!("STAC GeoParquet: a column of type {t}"))),
    })
}

/// Writes the units that PROJJSON has names for as objects, as it writes other units, so that they fit
/// one column. Returns whether there were any.
fn expand_units(projjson: &mut Value) -> bool {
    let mut expanded = false;
    match projjson {
        Value::Object(map) => {
            for (key, value) in map {
                let unit = match value.as_str().filter(|_| key == "unit") {
                    Some("metre") => json!({ "type": "LinearUnit", "name": "metre", "conversion_factor": 1.0 }),
                    Some("degree") => json!({ "type": "AngularUnit", "name": "degree", "conversion_factor": 0.0174532925199433 }),
                    Some("unity") => json!({ "type": "ScaleUnit", "name": "unity", "conversion_factor": 1.0 }),
                    _ => {
                        expanded |= expand_units(value);
                        continue;
                    }
                };
                *value = unit;
                expanded = true;
            }
        }
        Value::Array(values) => values.iter_mut().for_each(|value| expanded |= expand_units(value)),
        _ => {}
    }
    expanded
}

/// Encodes `items` as a STAC GeoParquet file.
pub(crate) fn to_bytes(items: &[Value]) -> Result<Vec<u8>> {
    let error = |e: &dyn std::fmt::Display| Error::InvalidData(format!("STAC GeoParquet: {e}"));
    let text = |names: &[&str]| Type::Struct(names.iter().map(|n| (n.to_string(), Type::Text)).collect());
    // The columns whose types the specification gives are of those types even when no item has a value.
    let mut columns: Vec<(&str, Type)> = MEMBERS
        .iter()
        .map(|&name| {
            let t = match name {
                "stac_extensions" => Type::List(Box::new(Type::Text)),
                "links" => Type::List(Box::new(text(&["href", "rel", "type", "title"]))),
                _ => Type::Null,
            };
            (name, t)
        })
        .collect();
    let mut mixed = Vec::new();
    for item in items {
        for (name, t) in &mut columns[..MEMBERS.len()] {
            if let Some(value) = item.get(*name) {
                let other = Type::of(value, name, &mut mixed);
                *t = std::mem::replace(t, Type::Null).with(other, name, &mut mixed);
            }
        }
        let properties = item["properties"].as_object();
        check_property_names(properties.into_iter().flat_map(|p| p.keys()))?;
        for (name, value) in properties.into_iter().flatten() {
            let other = Type::of_property(name, value, &mut mixed);
            match columns[MEMBERS.len()..].iter_mut().find(|(n, _)| n == name) {
                Some((_, t)) => *t = std::mem::replace(t, Type::Null).with(other, name, &mut mixed),
                None => columns.push((name, other)),
            }
        }
    }
    if !items.iter().any(|item| item.get("collection").is_some()) {
        columns.retain(|(name, _)| *name != "collection");
    }
    if mixed.iter().any(|path| path.starts_with(PROJJSON) && path.ends_with(".unit")) {
        let mut items = items.to_vec();
        let units = items.iter_mut().filter_map(|item| item["properties"].get_mut(PROJJSON)).fold(false, |any, p| expand_units(p) | any);
        if units {
            return to_bytes(&items);
        }
    }
    if !mixed.is_empty() {
        crate::warnings::warn(format!("STAC GeoParquet: values of several types are written as text: {}", mixed.join(", ")));
    }
    let mut empty = Vec::new();
    columns.iter().for_each(|(name, t)| t.without_fields(name, &mut empty));
    if !empty.is_empty() {
        crate::warnings::warn(format!("STAC GeoParquet: objects without fields are written as text: {}", empty.join(", ")));
    }

    let mut fields = Vec::new();
    let mut arrays: Vec<ArrayRef> = Vec::new();
    for (name, mut t) in columns {
        let member = MEMBERS.contains(&name);
        let values: Vec<_> = items.iter().map(|item| if member { item.get(name) } else { item["properties"].get(name) }).collect();
        let is_time = |v: &&Value| v.is_null() || v.as_str().is_some_and(|s| instant(s).is_some());
        if !member && TIMES.contains(&name) && values.iter().flatten().all(is_time) {
            t = Type::Time;
        }
        let array = column(&t, &values);
        fields.push(Field::new(name, array.data_type().clone(), true));
        arrays.push(array);
    }
    let (geometry, types) = geometries(items)?;
    let (bbox, extent, wraps) = bounds(items);
    // After the version and extensions.
    for (name, array) in [(BBOX, bbox), (GEOMETRY, geometry)] {
        fields.insert(4, Field::new(name, array.data_type().clone(), true));
        arrays.insert(4, array);
    }
    let batch = RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays).map_err(|e| error(&e))?;

    let corner = |name: &str| json!([BBOX, name]);
    let mut primary = json!({
        "encoding": "WKB",
        "geometry_types": types,
    });
    // GeoParquet does not support it for geometries across the antimeridian: readers would skip them.
    if !wraps {
        primary["covering"] =
            json!({ "bbox": { "xmin": corner("xmin"), "ymin": corner("ymin"), "xmax": corner("xmax"), "ymax": corner("ymax") } });
    }
    if let Some(extent) = extent {
        primary["bbox"] = json!(extent);
    }
    let geo = json!({ "version": "1.1.0", "primary_column": GEOMETRY, "columns": { GEOMETRY: primary } });
    let metadata = [("geo", geo), ("stac-geoparquet", json!({ "version": "1.1.0" }))];
    let properties = WriterProperties::builder()
        .set_compression(compression())
        .set_key_value_metadata(Some(metadata.map(|(key, value)| KeyValue::new(key.into(), value.to_string())).into()))
        .build();
    let mut writer = ArrowWriter::try_new(ColumnOrderWriter::new(Vec::new()), batch.schema(), Some(properties)).map_err(|e| error(&e))?;
    let leaves = parquet::arrow::ArrowSchemaConverter::new().convert(&batch.schema()).map_err(|e| error(&e))?.num_columns();
    writer.inner_mut().set_columns(leaves);
    writer.write(&batch).map_err(|e| error(&e))?;
    Ok(writer.into_inner().map_err(|e| error(&e))?.finish()?)
}

fn compression() -> Compression {
    #[cfg(feature = "libzstd")]
    return Compression::ZSTD(Default::default());
    #[cfg(not(feature = "libzstd"))]
    return Compression::SNAPPY;
}

/// The items' geometries as WKB, and the types among them.
fn geometries(items: &[Value]) -> Result<(ArrayRef, Vec<&str>)> {
    let mut types: Vec<&str> = Vec::new();
    let mut encoded = Vec::with_capacity(items.len());
    for item in items {
        let geometry = &item[GEOMETRY];
        if geometry.is_null() {
            encoded.push(None);
            continue;
        }
        if let Some(name) = geometry["type"].as_str().filter(|name| !types.contains(name)) {
            types.push(name);
        }
        encoded.push(Some(parse_geometry_value(geometry)?.to_wkb()));
    }
    types.sort_unstable();
    Ok((Arc::new(BinaryArray::from_iter(encoded)), types))
}

/// The items' bounding boxes, their extent, and whether any is across the antimeridian: its west is
/// greater than its east, and its extent is every longitude.
fn bounds(items: &[Value]) -> (ArrayRef, Option<[f64; 4]>, bool) {
    let boxes: Vec<Option<[f64; 4]>> = items.iter().map(|item| serde_json::from_value(item[BBOX].clone()).ok()).collect();
    let wraps = boxes.iter().flatten().any(|[w, _, e, _]| w > e);
    let extent = boxes.iter().flatten().map(|&[w, s, e, n]| if w > e { [-180.0, s, 180.0, n] } else { [w, s, e, n] });
    let extent = extent.reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]);
    let names = ["xmin", "ymin", "xmax", "ymax"];
    let fields: Fields = names.iter().map(|name| Field::new(*name, DataType::Float64, true)).collect();
    let columns = (0..4).map(|i| Arc::new(Float64Array::from_iter(boxes.iter().map(|b| b.map(|b| b[i])))) as ArrayRef).collect();
    let valid = NullBuffer::from_iter(boxes.iter().map(Option::is_some));
    (Arc::new(StructArray::new(fields, columns, Some(valid))), extent, wraps)
}

#[cfg(all(test, feature = "stac-validate"))]
mod tests {
    use super::*;

    #[test]
    fn mixed_projjson_units_are_written_as_objects() {
        let foot = json!({ "type": "LinearUnit", "name": "US survey foot", "conversion_factor": 0.3048006096012192 });
        let item = |id: &str, units: Value| {
            json!({ "type": "Feature", "id": id, "geometry": null, "links": [], "assets": {},
                "properties": { "datetime": "2024-06-01T00:00:00Z", "proj:projjson": { "parameters": units } } })
        };
        let units = |item: &Value| item["properties"]["proj:projjson"]["parameters"].clone();
        let mixed = item("a", json!([{ "unit": "degree" }, { "unit": foot }, { "unit": "unity" }]));
        let read = from_bytes(to_bytes(&[mixed, item("b", json!([{ "unit": "metre" }]))]).unwrap()).unwrap();
        assert_eq!(units(&read[0])[0]["unit"], json!({ "type": "AngularUnit", "name": "degree", "conversion_factor": 0.0174532925199433 }));
        assert_eq!(units(&read[0])[1]["unit"], foot);
        assert_eq!(units(&read[0])[2]["unit"]["type"], "ScaleUnit");
        assert_eq!(units(&read[1])[0]["unit"], json!({ "type": "LinearUnit", "name": "metre", "conversion_factor": 1.0 }));
        // Units that fit one column stay as they are.
        let named = json!([{ "unit": "degree" }, { "unit": "metre" }]);
        assert_eq!(units(&from_bytes(to_bytes(&[item("a", named.clone())]).unwrap()).unwrap()[0]), named);
    }

    /// An item with these properties, written and read back, and the warnings of writing it.
    fn round_trip(properties: &[Value]) -> (Vec<Value>, Vec<String>) {
        let items: Vec<Value> = properties
            .iter()
            .map(|p| {
                let mut item = json!({ "type": "Feature", "id": "a", "geometry": null, "links": [],
                    "assets": { "data": { "href": "a.tif" } }, "properties": { "datetime": "2024-06-01T00:00:00Z" } });
                item["properties"].as_object_mut().unwrap().extend(p.as_object().unwrap().clone());
                item
            })
            .collect();
        let (bytes, warnings) = crate::warnings::capture(|| to_bytes(&items).unwrap());
        (from_bytes(bytes).unwrap().into_iter().map(|item| item["properties"].clone()).collect(), warnings)
    }

    #[test]
    fn values_are_kept_or_named_in_a_warning() {
        let polygon = json!({ "type": "Polygon", "coordinates": [[[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 0.0]]] });
        let kept = json!({
            "source_id": u64::MAX,
            "created": "2020-01-01T00:00:00.123456Z",
            "updated": "1969-12-31T23:59:59.000007Z",
            "published": "2020-01-01T00:00:00.5Z",
            "proj:geometry": polygon,
        });
        let (read, warnings) = round_trip(&[kept.clone(), json!({ "proj:geometry": null })]);
        for (name, value) in kept.as_object().unwrap() {
            let expected = if name == "published" { json!("2020-01-01T00:00:00.500Z") } else { value.clone() };
            assert_eq!(read[0][name], expected);
        }
        assert!(read[1].get("proj:geometry").is_none() && warnings.is_empty(), "{read:?} {warnings:?}");

        let (read, warnings) = round_trip(&[json!({ "custom": {}, "list": [{}], "some": {} }), json!({ "some": { "a": 1 } })]);
        assert_eq!((&read[0]["custom"], &read[0]["list"], &read[0]["some"]), (&json!("{}"), &json!(["{}"]), &json!({})));
        assert!(warnings.len() == 1 && warnings[0].ends_with("without fields are written as text: custom, list"), "{warnings:?}");
        let (read, warnings) = round_trip(&[json!({ "n": u64::MAX }), json!({ "n": -1 })]);
        assert_eq!((&read[0]["n"], &read[1]["n"]), (&json!(u64::MAX.to_string()), &json!("-1")));
        assert!(warnings.len() == 1 && warnings[0].ends_with(": n"), "{warnings:?}");
        // Integers become floating-point numbers beside others only where these can hold them.
        let long = 9007199254740993i64;
        let (read, warnings) = round_trip(&[json!({ "a": [long, 1], "b": [1, 0.5], "c": [long, 1, 0.5] })]);
        assert_eq!((&read[0]["a"], &read[0]["b"]), (&json!([long, 1]), &json!([1.0, 0.5])));
        assert_eq!(read[0]["c"], json!([long.to_string(), "1", "0.5"]));
        assert!(warnings.len() == 1 && warnings[0].ends_with(": c"), "{warnings:?}");
    }

    #[test]
    fn files_without_the_columns_of_items_are_refused_even_when_empty() {
        for rows in [0, 1] {
            let array: ArrayRef = Arc::new(Int64Array::from(vec![1; rows]));
            let batch = RecordBatch::try_from_iter([("id", array)]).unwrap();
            let mut writer = ArrowWriter::try_new(Vec::new(), batch.schema(), None).unwrap();
            writer.write(&batch).unwrap();
            let error = from_bytes(writer.into_inner().unwrap()).unwrap_err().to_string();
            assert!(error.contains("no column 'geometry'"), "{rows}: {error}");
        }
    }
}
