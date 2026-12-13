//! A bounding-box read of a GeoParquet file keeps the rows whose geometry intersects the box, as
//! GDAL 3.13.3 tests it, not those whose covering bounding box (a Float32 one is rounded outwards)
//! or whose geometry's own bounding box meets the box.
#![cfg(feature = "parquet")]

use std::sync::Arc;
use terrio::arrow::arrow_array::cast::AsArray;
use terrio::arrow::arrow_array::types::Int64Type;
use terrio::arrow::arrow_array::{Array, ArrayRef, BinaryArray, Float32Array, Int64Array, RecordBatch, StructArray};
use terrio::arrow::arrow_schema::{DataType, Field, Schema};
use terrio::arrow::{GeoParquetReadOptions, open_geoparquet};
use terrio::{FieldValue, VectorOpenOptions};

const BOX: (f64, f64, f64, f64) = (1.0, 1.0, 2.0, 2.0);

fn point(x: f64, y: f64) -> Vec<u8> {
    let mut b = vec![1, 1, 0, 0, 0];
    b.extend(x.to_le_bytes());
    b.extend(y.to_le_bytes());
    b
}

/// The triangle `(0, 0), (a, 0), (0, a)`.
fn triangle(a: f64) -> Vec<u8> {
    let mut b = vec![1, 3, 0, 0, 0, 1, 0, 0, 0, 4, 0, 0, 0];
    for (x, y) in [(0.0, 0.0), (a, 0.0), (0.0, a), (0.0, 0.0)] {
        b.extend(x.to_le_bytes());
        b.extend(y.to_le_bytes());
    }
    b
}

/// A point inside `depth` geometry collections.
fn nested(depth: usize, x: f64, y: f64) -> Vec<u8> {
    let mut b = point(x, y);
    for _ in 0..depth {
        let mut outer = vec![1, 7, 0, 0, 0, 1, 0, 0, 0];
        outer.extend(b);
        b = outer;
    }
    b
}

/// Seven rows in four row groups: the covering of row 0 touches the box at its corner while its
/// point does not; row 1's point lies on the box's corner; row 2 is far from the box; row 3 has
/// a covering that holds the box and a point inside it; the bounding box of row 4's triangle
/// overlaps the box but the triangle does not reach it; row 5's triangle touches the box's corner;
/// row 6 is a point in the box, inside 40 geometry collections.
fn file() -> tempfile::NamedTempFile {
    let points = [point(0.5, 0.5), point(1.0, 1.0), point(9.0, 9.0), point(1.5, 1.5), triangle(1.5), triangle(2.0), nested(40, 1.5, 1.5)];
    let covering = [
        [0.0f32, 0.0, 1.0, 1.0],
        [1.0, 1.0, 1.0, 1.0],
        [9.0, 9.0, 9.0, 9.0],
        [0.0, 0.0, 3.0, 3.0],
        [0.0, 0.0, 1.5, 1.5],
        [0.0, 0.0, 2.0, 2.0],
        [1.5, 1.5, 1.5, 1.5],
    ];
    let member = |i: usize| -> (Arc<Field>, ArrayRef) {
        let name = ["xmin", "ymin", "xmax", "ymax"][i];
        (Arc::new(Field::new(name, DataType::Float32, true)), Arc::new(Float32Array::from_iter_values(covering.iter().map(|c| c[i]))))
    };
    let bbox = StructArray::from(vec![member(0), member(1), member(2), member(3)]);
    let geometry = BinaryArray::from_iter_values(points.iter().map(Vec::as_slice));
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("geometry", DataType::Binary, true),
        Field::new("geometry_bbox", bbox.data_type().clone(), true),
    ]));
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![Arc::new(Int64Array::from(vec![0, 1, 2, 3, 4, 5, 6])), Arc::new(geometry), Arc::new(bbox)],
    )
    .unwrap();
    let geo = serde_json::json!({
        "version": "1.1.0", "primary_column": "geometry",
        "columns": {"geometry": {
            "encoding": "WKB", "geometry_types": [],
            "covering": {"bbox": {
                "xmin": ["geometry_bbox", "xmin"], "ymin": ["geometry_bbox", "ymin"],
                "xmax": ["geometry_bbox", "xmax"], "ymax": ["geometry_bbox", "ymax"],
            }},
        }},
    });
    let props = parquet::file::properties::WriterProperties::builder()
        .set_max_row_group_row_count(Some(2))
        .set_key_value_metadata(Some(vec![parquet::file::metadata::KeyValue::new("geo".into(), geo.to_string())]))
        .build();
    let file = tempfile::Builder::new().prefix("bbox").suffix(".parquet").tempfile().unwrap();
    let mut w = parquet::arrow::ArrowWriter::try_new(file.reopen().unwrap(), schema, Some(props)).unwrap();
    w.write(&batch).unwrap();
    w.close().unwrap();
    file
}

#[test]
fn arrow_bbox_read_keeps_the_rows_whose_geometry_meets_the_box() {
    let file = file();
    let options = GeoParquetReadOptions { bbox: Some(BOX), ..Default::default() };
    let batches = open_geoparquet(file.path().to_str().unwrap(), &options).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
    let ids: Vec<i64> =
        batches.iter().flat_map(|b| b.column_by_name("id").unwrap().as_primitive::<Int64Type>().values().to_vec()).collect();
    // row 1's point lies exactly on the box's corner, row 5's triangle touches it: kept
    assert_eq!(ids, [1, 3, 5, 6]);
}

#[test]
fn feature_bbox_read_keeps_the_rows_whose_geometry_meets_the_box() {
    let file = file();
    let options = VectorOpenOptions { spatial_filter: Some(BOX), ..Default::default() };
    let layer = terrio::open_vector(file.path().to_str().unwrap(), &options).unwrap().layers.remove(0);
    let id = layer.schema.fields().iter().position(|f| f.name == "id").unwrap();
    let ids: Vec<_> = layer.features.iter().map(|f| f.attributes[id].clone()).collect();
    assert_eq!(ids, [FieldValue::Integer(1), FieldValue::Integer(3), FieldValue::Integer(5), FieldValue::Integer(6)]);
}

/// A query that reads no geometry leaves it undecoded, but the rows are those of the same read
/// with the geometry.
#[test]
fn feature_bbox_read_without_geometry_keeps_the_same_rows() {
    let file = file();
    let path = file.path().to_str().unwrap();
    let stem = file.path().file_stem().unwrap().to_str().unwrap();
    let options = VectorOpenOptions { spatial_filter: Some(BOX), ..Default::default() };
    let layer = terrio::ops::sql::query_path_with(
        path,
        &format!("SELECT id FROM \"{stem}\""),
        &options,
        Some(terrio::ops::vector_filter::GeometryConversion::NoGeometry),
    )
    .unwrap();
    let ids: Vec<_> = layer.features.iter().map(|f| f.attributes[0].clone()).collect();
    assert_eq!(ids, [FieldValue::Integer(1), FieldValue::Integer(3), FieldValue::Integer(5), FieldValue::Integer(6)]);
}

/// A box with infinite sides holds every geometry, in both readers.
#[test]
fn an_infinite_box_keeps_every_row() {
    let file = file();
    let path = file.path().to_str().unwrap();
    let everything = (f64::NEG_INFINITY, f64::NEG_INFINITY, f64::INFINITY, f64::INFINITY);
    let options = GeoParquetReadOptions { bbox: Some(everything), ..Default::default() };
    let batches = open_geoparquet(path, &options).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
    let ids: Vec<i64> =
        batches.iter().flat_map(|b| b.column_by_name("id").unwrap().as_primitive::<Int64Type>().values().to_vec()).collect();
    let features = |rect| {
        let options = VectorOpenOptions { spatial_filter: Some(rect), ..Default::default() };
        let layer = terrio::open_vector(path, &options).unwrap().layers.remove(0);
        let id = layer.schema.fields().iter().position(|f| f.name == "id").unwrap();
        layer
            .features
            .iter()
            .map(|f| match f.attributes[id] {
                FieldValue::Integer(i) => i,
                _ => unreachable!(),
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(features(everything), [0, 1, 2, 3, 4, 5, 6]);
    assert_eq!(ids, [0, 1, 2, 3, 4, 5, 6]);
    // half of the plane: the triangles reach across x = 0.2 and y = 0.2
    let half = (0.2, f64::NEG_INFINITY, f64::INFINITY, f64::INFINITY);
    let options = GeoParquetReadOptions { bbox: Some(half), ..Default::default() };
    let batches = open_geoparquet(path, &options).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
    let arrow: Vec<i64> =
        batches.iter().flat_map(|b| b.column_by_name("id").unwrap().as_primitive::<Int64Type>().values().to_vec()).collect();
    assert_eq!(arrow, [0, 1, 2, 3, 4, 5, 6]);
    assert_eq!(features(half), arrow);
}

/// The Arrow bbox reader tests deeply nested WKB collections (past the recursive decoder's 64-level
/// limit) iteratively across Binary, BinaryView, and Dictionary<Int32, Binary> geometry arrays: a
/// point inside the box and a straddling triangle that touches the box are kept, while a straddling
/// triangle that misses the box is dropped.
#[test]
fn arrow_bbox_read_handles_collections_deeper_than_decoder_limit() {
    use arrow_array::{BinaryViewArray, DictionaryArray, Int32Array};

    let wrap = |depth: usize, mut b: Vec<u8>| {
        for _ in 0..depth {
            let mut outer = vec![1, 7, 0, 0, 0, 1, 0, 0, 0];
            outer.extend(b);
            b = outer;
        }
        b
    };
    let geoms = [wrap(65, point(1.5, 1.5)), wrap(65, triangle(2.0)), wrap(65, triangle(1.5))];
    let covering = [[1.5f32, 1.5, 1.5, 1.5], [0.0, 0.0, 2.0, 2.0], [0.0, 0.0, 1.5, 1.5]];
    let member = |i: usize| -> (Arc<Field>, ArrayRef) {
        let name = ["xmin", "ymin", "xmax", "ymax"][i];
        (Arc::new(Field::new(name, DataType::Float32, true)), Arc::new(Float32Array::from_iter_values(covering.iter().map(|c| c[i]))))
    };

    let binary: ArrayRef = Arc::new(BinaryArray::from_iter_values(geoms.iter().map(Vec::as_slice)));
    let binary_view: ArrayRef = Arc::new(BinaryViewArray::from_iter_values(geoms.iter().map(Vec::as_slice)));
    let dict_values: ArrayRef = Arc::new(BinaryArray::from_iter_values(geoms.iter().map(Vec::as_slice)));
    let dict: ArrayRef = Arc::new(DictionaryArray::new(Int32Array::from(vec![0, 1, 2]), dict_values));

    for (label, geometry) in [("Binary", binary), ("BinaryView", binary_view), ("Dictionary", dict)] {
        let bbox = StructArray::from(vec![member(0), member(1), member(2), member(3)]);
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("geometry", geometry.data_type().clone(), true),
            Field::new("geometry_bbox", bbox.data_type().clone(), true),
        ]));
        let batch =
            RecordBatch::try_new(schema.clone(), vec![Arc::new(Int64Array::from(vec![0, 1, 2])), geometry, Arc::new(bbox)]).unwrap();
        let geo = serde_json::json!({
            "version": "1.1.0", "primary_column": "geometry",
            "columns": {"geometry": {
                "encoding": "WKB", "geometry_types": [],
                "covering": {"bbox": {
                    "xmin": ["geometry_bbox", "xmin"], "ymin": ["geometry_bbox", "ymin"],
                    "xmax": ["geometry_bbox", "xmax"], "ymax": ["geometry_bbox", "ymax"],
                }},
            }},
        });
        let props = parquet::file::properties::WriterProperties::builder()
            .set_key_value_metadata(Some(vec![parquet::file::metadata::KeyValue::new("geo".into(), geo.to_string())]))
            .build();
        let file = tempfile::Builder::new().prefix("bbox-deep").suffix(".parquet").tempfile().unwrap();
        let mut w = parquet::arrow::ArrowWriter::try_new(file.reopen().unwrap(), schema, Some(props)).unwrap();
        w.write(&batch).unwrap();
        w.close().unwrap();

        let path = file.path().to_str().unwrap();
        let options = GeoParquetReadOptions { bbox: Some(BOX), ..Default::default() };
        let batches = open_geoparquet(path, &options).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        let ids: Vec<i64> =
            batches.iter().flat_map(|b| b.column_by_name("id").unwrap().as_primitive::<Int64Type>().values().to_vec()).collect();
        assert_eq!(ids, [0, 1], "arrow {label}");

        // The feature stream reader must also keep the intersecting depth-65 rows rather than
        // dropping them when the recursive WKB decoder returns None.
        let vopts = VectorOpenOptions { spatial_filter: Some(BOX), ..Default::default() };
        let stream_ids: Vec<i64> = terrio::stream::open_layers(path, &vopts, 64)
            .unwrap()
            .remove(0)
            .read_all()
            .unwrap()
            .features
            .into_iter()
            .map(|f| match f.attributes[0] {
                FieldValue::Integer(i) => i,
                ref other => panic!("expected integer id, got {other:?}"),
            })
            .collect();
        assert_eq!(stream_ids, [0, 1], "stream {label}");
    }
}

/// Extreme coordinate scales (1e200 crossing lines, 1e300 triangles enclosing tiny 1e-100 boxes,
/// and 1e308 lines passing just below tiny 1e-100 boxes) must neither overflow nor underflow the
/// exact spatial predicate in eager or Arrow bbox reads.
#[test]
fn large_scale_crossing_line_is_not_dropped_by_orientation_overflow() {
    let wkb_line = |pts: &[(f64, f64)]| {
        let mut wkb = vec![1, 2, 0, 0, 0];
        wkb.extend((pts.len() as u32).to_le_bytes());
        for &(x, y) in pts {
            wkb.extend(x.to_le_bytes());
            wkb.extend(y.to_le_bytes());
        }
        wkb
    };
    let wkb_poly = |ring: &[(f64, f64)]| {
        let mut wkb = vec![1, 3, 0, 0, 0, 1, 0, 0, 0];
        wkb.extend((ring.len() as u32).to_le_bytes());
        for &(x, y) in ring {
            wkb.extend(x.to_le_bytes());
            wkb.extend(y.to_le_bytes());
        }
        wkb
    };
    let check = |name: &str, wkb: Vec<u8>, query: (f64, f64, f64, f64), expect_kept: bool| {
        let geometry: ArrayRef = Arc::new(BinaryArray::from_iter_values([wkb.as_slice()]));
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false), Field::new("geometry", DataType::Binary, true)]));
        let batch = RecordBatch::try_new(schema.clone(), vec![Arc::new(Int64Array::from(vec![0])), geometry]).unwrap();
        let geo = serde_json::json!({
            "version": "1.1.0", "primary_column": "geometry",
            "columns": {"geometry": {"encoding": "WKB", "geometry_types": []}},
        });
        let props = parquet::file::properties::WriterProperties::builder()
            .set_key_value_metadata(Some(vec![parquet::file::metadata::KeyValue::new("geo".into(), geo.to_string())]))
            .build();
        let file = tempfile::Builder::new().prefix("bbox-extreme").suffix(".parquet").tempfile().unwrap();
        let mut w = parquet::arrow::ArrowWriter::try_new(file.reopen().unwrap(), schema, Some(props)).unwrap();
        w.write(&batch).unwrap();
        w.close().unwrap();

        let path = file.path().to_str().unwrap();
        let expected_len = usize::from(expect_kept);
        let ds = terrio::open_vector(path, &VectorOpenOptions { spatial_filter: Some(query), ..Default::default() }).unwrap();
        assert_eq!(ds.layers[0].features.len(), expected_len, "eager {name}");
        let batches = open_geoparquet(path, &GeoParquetReadOptions { bbox: Some(query), ..Default::default() })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let ids: Vec<i64> =
            batches.iter().flat_map(|b| b.column_by_name("id").unwrap().as_primitive::<Int64Type>().values().to_vec()).collect();
        assert_eq!(ids.len(), expected_len, "arrow {name}");
    };

    let s = 1e200_f64;
    check("1e200 crossing line", wkb_line(&[(0.0, 0.0), (3.0 * s, 3.0 * s)]), (s, s, 2.0 * s, 2.0 * s), true);
    check(
        "1e300 triangle enclosing 1e-100 box",
        wkb_poly(&[(0.0, 0.0), (1e300, 1e300), (0.0, 1e300), (0.0, 0.0)]),
        (2e-101, 1e-100, 3e-101, 2e-100),
        true,
    );
    check("1e308 line below 1e-100 box", wkb_line(&[(-1e308, 0.0), (1e308, 1e-100)]), (-1.0, 7e-101, 1.0, 8e-101), false);
}
