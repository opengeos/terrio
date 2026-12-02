//! Explicit real-file cross-reads through the public Rust API against the installed GDAL/OGR.
//!
//! Reference: GDAL 3.12.1 and 3.10.3 Python bindings. Both sides are normalized to one JSON
//! form before comparison: Boolean values as integers 0 and 1, binary values as lowercase hex,
//! dates as `YYYY-MM-DD` and date-times in GDAL's ISO 8601 form.
#![cfg(fs)]

use serde_json::{Value, json};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use terrio::FieldValue;
use terrio::vector::cursor::{FeatureCursor, GeometryRead};
use terrio::vector::schema::FieldKind;

const OGR_ROWS: &str = r#"
import json
import sys
from osgeo import gdal, ogr

gdal.UseExceptions()
source = gdal.OpenEx(sys.argv[1], gdal.OF_VECTOR)
layer = source.GetLayer(0)
definition = layer.GetLayerDefn()
fields = [definition.GetFieldDefn(i) for i in range(definition.GetFieldCount())]
srs = layer.GetSpatialRef()


def normalized(feature, index):
    # GetField reports these types differently across GDAL versions; use one JSON form.
    if not feature.IsFieldSetAndNotNull(index):
        return None
    kind = fields[index].GetType()
    if kind == ogr.OFTBinary:
        return feature.GetFieldAsBinary(index).hex()
    if kind == ogr.OFTDate:
        return feature.GetFieldAsString(index).replace('/', '-')
    if kind == ogr.OFTDateTime:
        return feature.GetFieldAsISO8601DateTime(index)
    value = feature.GetField(index)
    return int(value) if isinstance(value, bool) else value


print(json.dumps({
    'count': layer.GetFeatureCount(),
    'fields': [[field.GetName(), field.GetTypeName()] for field in fields],
    'epsg': srs.GetAuthorityCode(None) if srs else None,
}))
for feature in layer:
    geometry = feature.GetGeometryRef()
    print(json.dumps({
        'fid': feature.GetFID(),
        'values': [normalized(feature, i) for i in range(len(fields))],
        'wkb': geometry.ExportToIsoWkb(ogr.wkbNDR).hex() if geometry is not None else None,
    }))
"#;

fn value(value: &FieldValue) -> Value {
    match value {
        FieldValue::Integer(i) => json!(i),
        FieldValue::Float(f) => json!(f),
        FieldValue::Text(s) | FieldValue::Date(s) | FieldValue::DateTime(s) => json!(s),
        FieldValue::Boolean(b) => json!(i64::from(*b)),
        FieldValue::Blob(b) => json!(hex(b)),
        FieldValue::Null => Value::Null,
    }
}

fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        text.push(char::from(HEX[(byte >> 4) as usize]));
        text.push(char::from(HEX[(byte & 15) as usize]));
    }
    text
}

fn ogr_type(kind: FieldKind) -> &'static str {
    match kind {
        FieldKind::Int8 | FieldKind::UInt8 | FieldKind::Int16 | FieldKind::UInt16 | FieldKind::Int32 | FieldKind::Boolean => "Integer",
        FieldKind::UInt32 | FieldKind::Int64 | FieldKind::UInt64 => "Integer64",
        FieldKind::Float32 | FieldKind::Float64 => "Real",
        FieldKind::Text | FieldKind::Json => "String",
        FieldKind::Date => "Date",
        FieldKind::DateTime => "DateTime",
        FieldKind::Binary => "Binary",
        kind => panic!("no OGR mapping for {kind:?}"),
    }
}

#[cfg(target_os = "linux")]
fn read_bytes() -> Option<u64> {
    std::fs::read_to_string("/proc/self/io").ok()?.lines().find_map(|line| line.strip_prefix("rchar: ")?.parse().ok())
}

#[cfg(not(target_os = "linux"))]
fn read_bytes() -> Option<u64> {
    None
}

fn compare(python: &Path, path: &Path) {
    let mut child = Command::new(python).args(["-c", OGR_ROWS]).arg(path).stdout(Stdio::piped()).spawn().unwrap();
    let mut reference =
        BufReader::new(child.stdout.take().unwrap()).lines().map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap());
    let declaration = reference.next().expect("GDAL layer declaration");
    let first_read = read_bytes();
    let mut cursor = FeatureCursor::open(path, None, Default::default()).unwrap();
    let declared_fields: Vec<_> = cursor.schema().fields.iter().map(|f| json!([f.name, ogr_type(f.kind)])).collect();
    assert_eq!(json!(declared_fields), declaration["fields"], "{}", path.display());
    let code = cursor.schema().crs.as_ref().and_then(|crs| crs.code).map(|code| code.to_string());
    assert_eq!(code.as_deref(), declaration["epsg"].as_str(), "{}", path.display());
    let mut count = 0;
    let mut next = cursor.read_batch(1, GeometryRead::Omit).unwrap();
    if let (Some(start), Some(end)) = (first_read, read_bytes()) {
        let file_size = path.metadata().unwrap().len();
        println!("{}: {} bytes read through first record, file size {file_size}", path.display(), end - start);
        if path.file_name().unwrap() == "UScounties.fgb" {
            assert!(end - start < file_size / 10, "read too much before the first feature");
        }
    }
    while let Some(batch) = next {
        for row in batch.features {
            assert_eq!(row.ordinal, count);
            assert!(row.geometry.is_none());
            let expected = reference.next().expect("GDAL feature");
            if cursor.schema().native_id_field.is_some() {
                assert_eq!(row.native_id, expected["fid"].as_i64(), "{} row {count}", path.display());
            } else {
                assert_eq!(row.native_id, None);
            }
            let attrs: Vec<_> = row.attributes.iter().map(value).collect();
            assert_eq!(json!(attrs), expected["values"], "{} row {count}", path.display());
            let selected = cursor.reread(&row.locator, GeometryRead::Decode).unwrap();
            assert_eq!(selected.locator, row.locator);
            assert_eq!(selected.attributes, row.attributes);
            let actual = selected.geometry.map(|geometry| hex(&geometry.to_wkb()));
            assert!(actual.as_deref() == expected["wkb"].as_str(), "{} row {count} ISO WKB differs", path.display());
            count += 1;
        }
        next = cursor.read_batch(97, GeometryRead::Omit).unwrap();
    }
    assert_eq!(Some(count), declaration["count"].as_u64());
    assert!(reference.next().is_none());
    assert!(child.wait().unwrap().success());
    println!("{}: {count} rows matched OGR schema, values and ISO WKB", path.display());
}

#[test]
#[ignore = "requires GDAL Python bindings and real files; run the vector-cursor conformance suite"]
fn declared_schemas_and_located_features_match_gdal() {
    let data = PathBuf::from(std::env::var_os("TERRIO_TEST_DATA").expect("TERRIO_TEST_DATA is required"));
    let python = PathBuf::from(std::env::var_os("GDAL_PYTHON").unwrap_or_else(|| "python3".into()));
    compare(&python, &data.join("UScounties.fgb"));
    compare(&python, &data.join("countries.gpkg"));
    let temporary = tempfile::tempdir().unwrap();
    let unindexed = temporary.path().join("unindexed.fgb");
    assert!(Command::new(&python)
        .args(["-c", "from osgeo import gdal; import sys; gdal.UseExceptions(); gdal.VectorTranslate(sys.argv[2], sys.argv[1], format='FlatGeobuf', layerCreationOptions=['SPATIAL_INDEX=NO'])"])
        .arg(data.join("countries.geojson"))
        .arg(&unindexed)
        .status()
        .unwrap()
        .success());
    compare(&python, &unindexed);
}
