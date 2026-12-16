//! Parquet list columns typed and read as GDAL 3.13.3's Parquet driver types and reads them
//! (`tests/data/parquet_lists`, from `scripts/make_parquet_lists_fixtures.py`): every column's OGR
//! type (the lists, and the JSON of lists of lists, lists of structs and maps), and every value of
//! each row, read whole, from memory and as a stream.

use serde_json::Value;
use terrio::ops::vector_schema::{OgrFieldSubType, OgrType};
use terrio::{FieldValue, Layer};

fn data(name: &str) -> String {
    format!("{}/tests/data/parquet_lists/{name}", env!("CARGO_MANIFEST_DIR"))
}

fn expected() -> serde_json::Map<String, Value> {
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(data("expected.json")).unwrap()).unwrap();
    doc["fields"].as_object().unwrap().clone()
}

/// A value as GDAL's Python bindings give it: the elements of boolean lists as 0 or 1, the JSON
/// of JSON fields as text, null for null.
fn as_gdal(v: &FieldValue, t: OgrType) -> Value {
    match v {
        FieldValue::Null => Value::Null,
        FieldValue::Text(s) if t.field_type.is_list() => {
            let list: Value = serde_json::from_str(s).unwrap_or_else(|e| panic!("{s} is no JSON list: {e}"));
            let boolean = t.subtype == OgrFieldSubType::Boolean;
            Value::Array(
                list.as_array()
                    .unwrap()
                    .iter()
                    .map(|e| if boolean { Value::from(u8::from(e.as_bool().unwrap())) } else { e.clone() })
                    .collect(),
            )
        }
        FieldValue::Text(s) => Value::from(s.as_str()),
        other => panic!("unexpected value {other:?}"),
    }
}

fn check(case: &str, layer: &Layer, type_of: impl Fn(usize) -> OgrType) {
    let want = expected();
    let fields = layer.schema.fields();
    assert_eq!(fields.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), want.keys().map(String::as_str).collect::<Vec<_>>(), "{case}");
    for (i, (name, want)) in want.iter().enumerate() {
        let t = type_of(i);
        assert_eq!(
            (t.field_type.name(), t.subtype.name()),
            (want["type"].as_str().unwrap(), want["subtype"].as_str().unwrap()),
            "{case}: type of {name}"
        );
        let values: Vec<Value> = layer.features.iter().map(|f| as_gdal(&f.attributes[i], t)).collect();
        assert_eq!(&Value::Array(values), &want["values"], "{case}: values of {name}");
    }
}

#[test]
fn parquet_lists_are_gdal_lists() {
    let path = data("lists.parquet");
    let ds = terrio::open_vector(&path, &Default::default()).unwrap();
    let layer = &ds.layers[0];
    check("file", layer, |i| ds.ogr_type(layer, i));

    let ds = terrio::memory::open_vector_bytes(std::fs::read(&path).unwrap(), "lists.parquet", &Default::default()).unwrap();
    check("in memory", &ds.layers[0], |i| ds.ogr_type(&ds.layers[0], i));

    let reader = terrio::stream::open_layers(&path, &Default::default(), 2).unwrap().remove(0);
    let types: Vec<OgrType> = (0..reader.layer().schema.len()).map(|i| reader.ogr_type(i)).collect();
    check("streamed", &reader.read_all().unwrap(), |i| types[i]);

    // Bytes the caller fetches (the JavaScript package's remote reads).
    let bytes = std::fs::read(&path).unwrap();
    let file = terrio::sparse::SparseFile::new(bytes.len() as u64);
    file.insert(0, &bytes);
    let ds = terrio::vector::read_geoparquet_sparse_dataset(&file, "lists.parquet", None, None, None).unwrap();
    check("sparse", &ds.layers[0], |i| ds.ogr_type(&ds.layers[0], i));
}

#[test]
fn parquet_list_types_are_exported_in_the_schema() {
    let schema = terrio::ops::vector_schema::export_schema_path(&data("lists.parquet"), &[]).unwrap();
    let want = expected();
    for (f, (name, w)) in schema.layers[0].fields.iter().zip(&want) {
        assert_eq!(f.name.as_deref(), Some(name.as_str()));
        assert_eq!(f.field_type.as_deref(), w["type"].as_str(), "{name}");
        let subtype = w["subtype"].as_str().filter(|s| *s != "None");
        assert_eq!(f.sub_type.as_deref(), subtype, "{name}");
    }
}
