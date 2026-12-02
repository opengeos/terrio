use super::*;
use std::io::Write;

fn temporary(suffix: &str, bytes: &[u8]) -> tempfile::NamedTempFile {
    let mut file = tempfile::Builder::new().suffix(suffix).tempfile().unwrap();
    file.write_all(bytes).unwrap();
    file
}

#[cfg(feature = "flatgeobuf")]
mod flatgeobuf {
    use super::*;
    use crate::GeometryType;
    use crate::drivers::vector::flatgeobuf::{NodeItem, calc_extent, sorted_index};
    use crate::vector::schema::{Dimension, FieldKind};
    use ::flatgeobuf::{
        Column, ColumnArgs, ColumnType, Crs, CrsArgs, Feature, FeatureArgs, Geometry, GeometryArgs, GeometryType as FgbType, Header,
        HeaderArgs,
    };
    use flatbuffers::FlatBufferBuilder;

    fn header(indexed: bool, count: u64) -> Vec<u8> {
        let mut b = FlatBufferBuilder::new();
        let name = b.create_string("measured");
        let number = b.create_string("number");
        let label = b.create_string("label");
        let quality = b.create_string("quality");
        let title = b.create_string("Labels");
        let description = b.create_string("Measured geometry");
        let organization = b.create_string("EPSG");
        let wkt = b.create_string("stored CRS definition");
        let metadata = b.create_string(r#"{"version":1}"#);
        let cols = [
            Column::create(&mut b, &ColumnArgs { name: Some(number), type_: ColumnType::ULong, nullable: false, ..Default::default() }),
            Column::create(
                &mut b,
                &ColumnArgs {
                    name: Some(label),
                    type_: ColumnType::String,
                    width: 2048,
                    precision: 1,
                    scale: 0,
                    nullable: false,
                    title: Some(title),
                    metadata: Some(metadata),
                    ..Default::default()
                },
            ),
            Column::create(&mut b, &ColumnArgs { name: Some(quality), type_: ColumnType::Bool, ..Default::default() }),
        ];
        let columns = b.create_vector(&cols);
        let crs = Crs::create(&mut b, &CrsArgs { org: Some(organization), code: 4326, wkt: Some(wkt), ..Default::default() });
        let header = Header::create(
            &mut b,
            &HeaderArgs {
                name: Some(name),
                description: Some(description),
                metadata: Some(metadata),
                crs: Some(crs),
                columns: Some(columns),
                geometry_type: FgbType::Polygon,
                has_z: true,
                has_m: true,
                features_count: count,
                index_node_size: if indexed { 16 } else { 0 },
                ..Default::default()
            },
        );
        b.finish_size_prefixed(header, None);
        let mut out = b"fgb\x03fgb\0".to_vec();
        out.extend_from_slice(b.finished_data());
        out
    }

    fn record(number: u64, label: &[u8], extra_measure: bool) -> Vec<u8> {
        let mut b = FlatBufferBuilder::new();
        let xy = b.create_vector(&[-0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.0, -0.0]);
        let z = b.create_vector(&[1.0, 2.0, 3.0, 4.0]);
        let m = b.create_vector(if extra_measure { &[5.0, 6.0, 7.0, 8.0, 9.0][..] } else { &[5.0, 6.0, 7.0, 8.0] });
        let geometry = Geometry::create(&mut b, &GeometryArgs { xy: Some(xy), z: Some(z), m: Some(m), ..Default::default() });
        let mut props = vec![0, 0];
        props.extend(number.to_le_bytes());
        props.extend([1, 0]);
        props.extend((label.len() as u32).to_le_bytes());
        props.extend(label);
        let properties = b.create_vector(&props);
        let feature =
            Feature::create(&mut b, &FeatureArgs { geometry: Some(geometry), properties: Some(properties), ..Default::default() });
        b.finish_size_prefixed(feature, None);
        b.finished_data().to_vec()
    }

    fn fixture(indexed: bool, records: &[Vec<u8>]) -> Vec<u8> {
        let mut out = header(indexed, records.len() as u64);
        if indexed && !records.is_empty() {
            let mut nodes: Vec<_> = (0..records.len())
                .map(|i| {
                    let mut node = NodeItem::bounds(i as f64, 0.0, i as f64 + 1.0, 1.0);
                    node.offset = i as u64;
                    node
                })
                .collect();
            let extent = calc_extent(&nodes);
            let (tree, order) = sorted_index(&mut nodes, &extent, |index| records[index].len() as u64).unwrap();
            tree.stream_write(&mut out).unwrap();
            for index in order {
                out.extend_from_slice(&records[index as usize]);
            }
        } else {
            for record in records {
                out.extend_from_slice(record);
            }
        }
        out
    }

    #[test]
    fn declared_empty_layer_keeps_dimensions_types_and_metadata() {
        let file = temporary(".fgb", &fixture(false, &[]));
        let mut cursor = FeatureCursor::open(file.path(), Some("measured"), Default::default()).unwrap();
        let schema = cursor.schema();
        assert_eq!(schema.name.as_deref(), Some("measured"));
        assert_eq!(schema.description.as_deref(), Some("Measured geometry"));
        assert_eq!(schema.metadata.as_deref(), Some(r#"{"version":1}"#));
        assert_eq!(schema.crs.as_ref().unwrap().code, Some(4326));
        assert_eq!(schema.crs.as_ref().unwrap().wkt.as_deref(), Some("stored CRS definition"));
        assert_eq!(schema.geometry.as_ref().unwrap().kind, Some(GeometryType::Polygon));
        assert_eq!(schema.geometry.as_ref().unwrap().z, Dimension::Required);
        assert_eq!(schema.geometry.as_ref().unwrap().m, Dimension::Required);
        assert_eq!(schema.fields.iter().map(|f| f.kind).collect::<Vec<_>>(), [FieldKind::UInt64, FieldKind::Text, FieldKind::Boolean]);
        assert_eq!(schema.fields[1].width, Some(2048));
        assert_eq!(schema.fields[1].precision, Some(1));
        assert_eq!(schema.fields[1].scale, Some(0));
        assert_eq!(schema.fields[1].title.as_deref(), Some("Labels"));
        assert!(!schema.fields[1].nullable);
        assert!(schema.fields[2].nullable);
        assert!(cursor.read_batch(32, GeometryRead::Decode).unwrap().is_none());
    }

    #[test]
    fn both_flatgeobuf_index_modes_bound_batches_and_reread_exact_rings() {
        for indexed in [false, true] {
            let label = "é".repeat(900);
            let bytes = fixture(
                indexed,
                &[record(8, label.as_bytes(), false), record(31, label.as_bytes(), false), record(7, label.as_bytes(), false)],
            );
            let file = temporary(".fgb", &bytes);
            let limits = CursorLimits { max_batch_bytes: 4500, ..Default::default() };
            let mut cursor = FeatureCursor::open(file.path(), None, limits).unwrap();
            let mut values = Vec::new();
            while let Some(batch) = cursor.read_batch(100, GeometryRead::Omit).unwrap() {
                assert_eq!(batch.features.len(), 1);
                assert!(batch.charged_bytes <= limits.max_batch_bytes);
                assert!(batch.charged_bytes >= 2 * label.len() + batch.features.capacity() * size_of::<LocatedFeature>());
                let feature = &batch.features[0];
                assert_eq!(feature.ordinal, values.len() as u64);
                assert_eq!(feature.native_id, None);
                assert_eq!(feature.geometry, None);
                assert_eq!(feature.attributes[1], FieldValue::Text(label.clone()));
                assert_eq!(feature.attributes[2], FieldValue::Null);
                let actual = cursor.reread(&feature.locator, GeometryRead::Decode).unwrap();
                assert_eq!(actual.ordinal, feature.ordinal);
                assert_eq!(actual.locator, feature.locator);
                assert_eq!(actual.geometry_dimensions, Some((true, true)));
                let Some(crate::Geometry::Polygon { exterior, .. }) = actual.geometry else { panic!("expected polygon") };
                let coords = &exterior.0;
                assert_eq!(coords.len(), 4);
                assert_eq!(coords.first().unwrap().x.to_bits(), (-0.0_f64).to_bits());
                assert_eq!(coords.last().unwrap().y.to_bits(), (-0.0_f64).to_bits());
                assert_eq!(coords.last().unwrap().z, Some(4.0));
                assert_eq!(coords.last().unwrap().m, Some(8.0));
                values.push(feature.attributes[0].as_i64().unwrap());
            }
            values.sort_unstable();
            assert_eq!(values, [7, 8, 31]);
        }
    }

    #[test]
    fn locators_are_bound_to_open_unchanged_source() {
        let file = temporary(".fgb", &fixture(false, &[record(3, b"ok", false)]));
        let mut cursor = FeatureCursor::open(file.path(), None, Default::default()).unwrap();
        let mut other = FeatureCursor::open(file.path(), None, Default::default()).unwrap();
        let batch = cursor.read_batch(1, GeometryRead::Omit).unwrap().unwrap();
        let locator = &batch.features[0].locator;
        assert!(matches!(other.reread(locator, GeometryRead::Decode), Err(Error::InvalidArgument(_))));
        file.as_file().set_len(8).unwrap();
        assert!(matches!(cursor.reread(locator, GeometryRead::Decode), Err(Error::InvalidData(_))));
        assert!(matches!(cursor.read_batch(1, GeometryRead::Omit), Err(Error::InvalidData(_))));
    }

    #[test]
    fn malformed_or_unrepresentable_records_are_refused() {
        for (bytes, error) in [
            (fixture(false, &[record(1u64 << 63, b"ok", false)]), "UInt64"),
            (fixture(false, &[record(3, b"\xff", false)]), "UTF-8"),
            (fixture(false, &[record(3, b"ok", true)]), "Z/M"),
        ] {
            let file = temporary(".fgb", &bytes);
            let mut cursor = FeatureCursor::open(file.path(), None, Default::default()).unwrap();
            let err = cursor.read_batch(1, GeometryRead::Decode).unwrap_err();
            assert!(err.to_string().contains(error), "{err}");
        }
        let mut bytes = fixture(false, &[record(3, b"ok", false)]);
        bytes.pop();
        let file = temporary(".fgb", &bytes);
        let mut cursor = FeatureCursor::open(file.path(), None, Default::default()).unwrap();
        assert!(matches!(cursor.read_batch(1, GeometryRead::Omit), Err(Error::InvalidData(_))));
    }

    #[test]
    fn giant_valid_size_prefix_refuses_before_payload_read() {
        let mut bytes = header(false, 1);
        let huge = 1_u32 << 30;
        bytes.extend(huge.to_le_bytes());
        let file = temporary(".fgb", &bytes);
        file.as_file().set_len(bytes.len() as u64 + u64::from(huge)).unwrap();
        let limits = CursorLimits { max_record_bytes: 4096, ..Default::default() };
        let mut cursor = FeatureCursor::open(file.path(), None, limits).unwrap();
        assert!(matches!(cursor.read_batch(1024, GeometryRead::Omit), Err(Error::ResourceLimit(_))));
    }

    #[test]
    fn record_above_the_batch_limit_is_refused_instead_of_ending_the_scan() {
        let label = "é".repeat(900);
        let file = temporary(".fgb", &fixture(false, &[record(1, label.as_bytes(), false), record(2, b"ok", false)]));
        let limits = CursorLimits { max_record_bytes: 1 << 20, max_batch_bytes: 1024, ..Default::default() };
        let mut cursor = FeatureCursor::open(file.path(), None, limits).unwrap();
        assert!(matches!(cursor.read_batch(8, GeometryRead::Omit), Err(Error::ResourceLimit(_))));
        // A handled scan error never turns into the end of the layer.
        for _ in 0..2 {
            let error = cursor.read_batch(8, GeometryRead::Omit).unwrap_err();
            assert!(matches!(error, Error::InvalidData(_)) && error.to_string().contains("reopen"), "{error}");
        }
    }

    #[test]
    fn failed_check_after_a_batch_ends_the_scan_instead_of_skipping_rows() {
        let file = temporary(".fgb", &fixture(false, &[record(1, b"first", false), record(2, b"second", false)]));
        let mut cursor = FeatureCursor::open(file.path(), None, Default::default()).unwrap();
        // The check before the batch passes; the check after it fails once.
        cursor.snapshot.fail_next_checks = Some(vec![None, Some("transient metadata failure")].into_iter());
        assert!(matches!(cursor.read_batch(1, GeometryRead::Omit), Err(Error::Io(_))));
        for _ in 0..2 {
            let error = cursor.read_batch(1, GeometryRead::Omit).unwrap_err();
            assert!(matches!(error, Error::InvalidData(_)) && error.to_string().contains("reopen"), "{error}");
        }
        let mut reopened = FeatureCursor::open(file.path(), None, Default::default()).unwrap();
        let rows = reopened.read_batch(8, GeometryRead::Omit).unwrap().unwrap().features;
        assert_eq!(rows.iter().map(|row| row.attributes[0].as_i64().unwrap()).collect::<Vec<_>>(), [1, 2]);
    }
}

#[cfg(feature = "sqlite")]
mod geopackage {
    use super::*;
    use crate::drivers::vector::sqlite::{Table, Value, write_database};
    use crate::vector::schema::{Dimension, FieldKind};

    fn table(name: &str, declaration: &str, rows: Vec<(i64, Vec<Value>)>) -> Table {
        Table { name: name.into(), sql: format!("CREATE TABLE {name} ({declaration})"), rows, autoindexes: Vec::new() }
    }

    fn text(s: &str) -> Value {
        Value::Text(s.into())
    }

    fn polygon() -> Value {
        let mut wkb = b"GP\0\x01".to_vec();
        wkb.extend(4326_i32.to_le_bytes());
        wkb.push(1);
        wkb.extend(3003_u32.to_le_bytes());
        wkb.extend(1_u32.to_le_bytes());
        wkb.extend(4_u32.to_le_bytes());
        for coordinate in [[-0.0_f64, 0.0, 1.0, 5.0], [1.0, 0.0, 2.0, 6.0], [0.0, 1.0, 3.0, 7.0], [0.0, -0.0, 4.0, 8.0]] {
            for value in coordinate {
                wkb.extend(value.to_le_bytes());
            }
        }
        Value::Blob(wkb)
    }

    fn fixture(wide: bool) -> tempfile::NamedTempFile {
        let tables = vec![
            table(
                "gpkg_contents",
                "table_name TEXT PRIMARY KEY, data_type TEXT, identifier TEXT, description TEXT",
                vec![
                    (1, vec![text("segments"), text("features"), text("Segments"), text("description")]),
                    (2, vec![text("other"), text("attributes"), Value::Null, Value::Null]),
                    (3, vec![text("empty"), text("features"), Value::Null, Value::Null]),
                ],
            ),
            table(
                "gpkg_geometry_columns",
                "table_name TEXT, column_name TEXT, geometry_type_name TEXT, srs_id INTEGER, z TINYINT, m TINYINT",
                vec![
                    (1, vec![text("segments"), text("shape"), text("POLYGON"), Value::Int(4326), Value::Int(1), Value::Int(2)]),
                    (2, vec![text("empty"), text("shape"), text("POINT"), Value::Int(4326), Value::Int(1), Value::Int(1)]),
                ],
            ),
            table(
                "gpkg_spatial_ref_sys",
                "srs_id INTEGER PRIMARY KEY, organization TEXT, organization_coordsys_id INTEGER, definition TEXT",
                vec![(4326, vec![Value::Null, text("EPSG"), Value::Int(4326), text("stored definition")])],
            ),
            table(
                "gpkg_data_columns",
                "table_name TEXT, column_name TEXT, title TEXT, mime_type TEXT",
                vec![(1, vec![text("segments"), text("tags"), text("Tags"), text("application/json")])],
            ),
            table(
                "segments",
                "id INTEGER /*comment*/ PRIMARY KEY, shape POLYGON, tiny TINYINT, small SMALLINT NOT NULL, medium MEDIUMINT, large INTEGER, rate FLOAT, valid BOOLEAN, tags TEXT(1024), payload BLOB",
                vec![
                    (
                        -91,
                        vec![
                            Value::Null,
                            polygon(),
                            Value::Int(4),
                            Value::Int(-8),
                            Value::Null,
                            Value::Int(i64::MAX),
                            Value::Int(7),
                            Value::Int(1),
                            text("{}"),
                            Value::Blob(vec![3; 128]),
                        ],
                    ),
                    (
                        12,
                        vec![
                            Value::Null,
                            Value::Null,
                            Value::Null,
                            Value::Int(11),
                            Value::Int(7),
                            Value::Null,
                            Value::Real(3.25),
                            Value::Int(0),
                            Value::Null,
                            Value::Blob(vec![7; if wide { 12288 } else { 128 }]),
                        ],
                    ),
                    (
                        410,
                        vec![
                            Value::Null,
                            Value::Blob(vec![9]),
                            Value::Null,
                            Value::Int(13),
                            Value::Null,
                            Value::Int(43),
                            Value::Null,
                            Value::Null,
                            Value::Null,
                            Value::Null,
                        ],
                    ),
                ],
            ),
            table(
                "other",
                "id INTEGER PRIMARY KEY DESC, label TEXT NOT NULL",
                vec![(-80, vec![Value::Int(77), text("first")]), (9, vec![Value::Int(1), text("last")])],
            ),
            table("empty", "id INTEGER PRIMARY KEY, shape POINT, message TEXT", vec![]),
        ];
        temporary(".gpkg", &write_database(&tables, &[], 10400, 0x47504b47).unwrap())
    }

    #[test]
    fn geopackage_native_ids_schema_geometry_and_source_bound_random_reads() {
        let file = fixture(false);
        assert!(matches!(FeatureCursor::open(file.path(), None, Default::default()), Err(Error::InvalidArgument(_))));
        let mut cursor = FeatureCursor::open(file.path(), Some("SEGMENTS"), Default::default()).unwrap();
        let schema = cursor.schema();
        assert_eq!(schema.native_id_field.as_deref(), Some("id"));
        assert_eq!(schema.geometry.as_ref().unwrap().m, Dimension::Optional);
        assert_eq!(schema.geometry.as_ref().unwrap().column.as_deref(), Some("shape"));
        assert_eq!(schema.crs.as_ref().unwrap().code, Some(4326));
        assert_eq!(
            schema.fields.iter().map(|field| field.kind).collect::<Vec<_>>(),
            [
                FieldKind::Int8,
                FieldKind::Int16,
                FieldKind::Int32,
                FieldKind::Int64,
                FieldKind::Float32,
                FieldKind::Boolean,
                FieldKind::Json,
                FieldKind::Binary
            ]
        );
        assert!(!schema.fields[1].nullable);
        assert_eq!(schema.fields[6].width, Some(1024));
        let rows = cursor.read_batch(50, GeometryRead::Omit).unwrap().unwrap().features;
        assert_eq!(
            rows.iter().map(|row| (row.ordinal, row.native_id)).collect::<Vec<_>>(),
            [(0, Some(-91)), (1, Some(12)), (2, Some(410))]
        );
        assert_eq!(rows[0].attributes[3], FieldValue::Integer(i64::MAX));
        assert_eq!(rows[0].attributes[4], FieldValue::Float(7.0));
        assert_eq!(rows[0].attributes[5], FieldValue::Boolean(true));
        let selected = cursor.reread(&rows[0].locator, GeometryRead::Decode).unwrap();
        assert_eq!(selected.geometry_dimensions, Some((true, true)));
        let Some(Geometry::Polygon { exterior, .. }) = selected.geometry else { panic!("expected polygon") };
        assert_eq!(exterior.0.len(), 4);
        assert_eq!(exterior.0[0].x.to_bits(), (-0.0_f64).to_bits());
        assert_eq!(exterior.0[3].y.to_bits(), (-0.0_f64).to_bits());
        assert_eq!(exterior.0[3].m, Some(8.0));
        assert!(cursor.reread(&rows[1].locator, GeometryRead::Decode).unwrap().geometry.is_none());
        assert!(matches!(cursor.reread(&rows[2].locator, GeometryRead::Decode), Err(Error::InvalidData(_))));
        let mut other = FeatureCursor::open(file.path(), Some("other"), Default::default()).unwrap();
        assert_eq!(other.schema().native_id_field, None);
        assert!(other.schema().fields[0].primary_key);
        let different = other.read_batch(30, GeometryRead::Decode).unwrap().unwrap().features;
        assert_eq!(different[0].native_id, None);
        assert_eq!(different[0].attributes[0], FieldValue::Integer(77));
        assert_eq!(other.reread(&different[0].locator, GeometryRead::Omit).unwrap().attributes, different[0].attributes);
        assert!(matches!(other.reread(&rows[0].locator, GeometryRead::Omit), Err(Error::InvalidArgument(_))));
        let mut empty = FeatureCursor::open(file.path(), Some("empty"), Default::default()).unwrap();
        assert_eq!(empty.schema().geometry.as_ref().unwrap().m, Dimension::Required);
        assert!(empty.read_batch(10, GeometryRead::Decode).unwrap().is_none());
    }

    #[test]
    fn overflow_payload_is_refused_and_previous_batch_is_delivered() {
        let file = fixture(true);
        let limits = CursorLimits { max_record_bytes: 4096, ..Default::default() };
        let mut cursor = FeatureCursor::open(file.path(), Some("segments"), limits).unwrap();
        let batch = cursor.read_batch(99, GeometryRead::Omit).unwrap().unwrap();
        assert_eq!(batch.features.len(), 1);
        assert_eq!(batch.features[0].native_id, Some(-91));
        assert!(matches!(cursor.read_batch(99, GeometryRead::Omit), Err(Error::ResourceLimit(_))));
        assert!(matches!(cursor.read_batch(99, GeometryRead::Omit), Err(Error::InvalidData(_))));
    }

    #[test]
    fn checked_sqlite_sidecars_invalidate_a_cursor() {
        let file = fixture(false);
        let mut cursor = FeatureCursor::open(file.path(), Some("segments"), Default::default()).unwrap();
        let batch = cursor.read_batch(1, GeometryRead::Omit).unwrap().unwrap();
        let mut wal = file.path().as_os_str().to_owned();
        wal.push("-wal");
        std::fs::write(&wal, b"wal").unwrap();
        assert!(matches!(FeatureCursor::open(file.path(), Some("segments"), Default::default()), Err(Error::Unsupported(_))));
        assert!(matches!(cursor.reread(&batch.features[0].locator, GeometryRead::Omit), Err(Error::InvalidData(_))));
        std::fs::remove_file(wal).unwrap();
        assert!(matches!(cursor.reread(&batch.features[0].locator, GeometryRead::Omit), Err(Error::InvalidData(_))));
    }

    fn gp(wkb: Vec<u8>) -> Value {
        let mut blob = b"GP\0\x01".to_vec();
        blob.extend(4326_i32.to_le_bytes());
        blob.extend(wkb);
        Value::Blob(blob)
    }

    fn wkb(kind: u32, counts: &[u32], coordinates: &[f64]) -> Vec<u8> {
        let mut out = vec![1];
        out.extend(kind.to_le_bytes());
        for count in counts {
            out.extend(count.to_le_bytes());
        }
        for value in coordinates {
            out.extend(value.to_le_bytes());
        }
        out
    }

    fn layer(geometry_type: &str, declaration: &str, rows: Vec<(i64, Vec<Value>)>, min_x: Value) -> tempfile::NamedTempFile {
        let tables = vec![
            table(
                "gpkg_contents",
                "table_name TEXT PRIMARY KEY, data_type TEXT, min_x DOUBLE",
                vec![(1, vec![text("layer"), text("features"), min_x])],
            ),
            table(
                "gpkg_geometry_columns",
                "table_name TEXT, column_name TEXT, geometry_type_name TEXT, srs_id INTEGER, z TINYINT, m TINYINT",
                vec![(1, vec![text("layer"), text("shape"), text(geometry_type), Value::Int(4326), Value::Int(0), Value::Int(0)])],
            ),
            table(
                "gpkg_spatial_ref_sys",
                "srs_id INTEGER PRIMARY KEY, organization TEXT, organization_coordsys_id INTEGER, definition TEXT",
                vec![(4326, vec![Value::Null, text("EPSG"), Value::Int(4326), text("stored definition")])],
            ),
            table("layer", declaration, rows),
        ];
        temporary(".gpkg", &write_database(&tables, &[], 10400, 0x47504b47).unwrap())
    }

    #[test]
    fn geometry_collection_columns_accept_multipart_subtypes_only() {
        let square = [0.0, 0.0, 1.0, 0.0, 1.0, 1.0, 0.0, 0.0];
        let mut multipolygon = wkb(6, &[1], &[]);
        multipolygon.extend(wkb(3, &[1, 4], &square));
        let file = layer(
            "GEOMETRYCOLLECTION",
            "id INTEGER PRIMARY KEY, shape GEOMETRYCOLLECTION",
            vec![(1, vec![Value::Null, gp(multipolygon)])],
            Value::Real(0.0),
        );
        let mut cursor = FeatureCursor::open(file.path(), None, Default::default()).unwrap();
        let rows = cursor.read_batch(8, GeometryRead::Decode).unwrap().unwrap().features;
        assert!(matches!(rows[0].geometry, Some(Geometry::MultiPolygon(_))));
        assert!(matches!(cursor.reread(&rows[0].locator, GeometryRead::Decode).unwrap().geometry, Some(Geometry::MultiPolygon(_))));

        let line = wkb(2, &[2], &[0.0, 0.0, 1.0, 1.0]);
        let file = layer("POINT", "id INTEGER PRIMARY KEY, shape POINT", vec![(1, vec![Value::Null, gp(line)])], Value::Real(0.0));
        let mut cursor = FeatureCursor::open(file.path(), None, Default::default()).unwrap();
        assert!(matches!(cursor.read_batch(8, GeometryRead::Decode), Err(Error::InvalidData(_))));
    }

    #[test]
    fn boolean_literal_defaults_fill_records_written_before_the_column() {
        let file = layer(
            "POINT",
            "id INTEGER PRIMARY KEY, shape POINT, label TEXT, flag BOOLEAN NOT NULL DEFAULT TRUE, off BOOLEAN DEFAULT false",
            vec![(1, vec![Value::Null, Value::Null, text("old")])],
            Value::Real(0.0),
        );
        let mut cursor = FeatureCursor::open(file.path(), None, Default::default()).unwrap();
        let rows = cursor.read_batch(8, GeometryRead::Decode).unwrap().unwrap().features;
        assert_eq!(rows[0].attributes, [FieldValue::Text("old".into()), FieldValue::Boolean(true), FieldValue::Boolean(false)]);
    }

    #[test]
    fn stored_nan_reads_as_null_in_metadata_and_is_refused_as_an_attribute() {
        let declaration = "id INTEGER PRIMARY KEY, shape POINT, value DOUBLE";
        let file = layer("POINT", declaration, vec![(1, vec![Value::Null, Value::Null, Value::Real(1.5)])], Value::Real(f64::NAN));
        let mut cursor = FeatureCursor::open(file.path(), None, Default::default()).unwrap();
        let rows = cursor.read_batch(8, GeometryRead::Omit).unwrap().unwrap().features;
        assert_eq!(rows[0].attributes, [FieldValue::Float(1.5)]);

        let file = layer("POINT", declaration, vec![(1, vec![Value::Null, Value::Null, Value::Real(f64::NAN)])], Value::Real(0.0));
        let mut cursor = FeatureCursor::open(file.path(), None, Default::default()).unwrap();
        let error = cursor.read_batch(8, GeometryRead::Omit).unwrap_err();
        assert!(error.to_string().contains("NaN"), "{error}");
    }
}
