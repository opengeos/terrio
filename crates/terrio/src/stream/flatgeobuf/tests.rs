use super::{FlatGeobufIndex, FlatGeobufWriteLimits, FlatGeobufWriteOptions};
use crate::drivers::vector::flatgeobuf as fgb;
use crate::stream::FeatureWriter;
use crate::vector::Coord;
use crate::vector::schema::{DeclaredCrs, DeclaredField, DeclaredGeometry, DeclaredSchema, Dimension, FieldKind};
use crate::{Error, Feature, FieldValue, Geometry, GeometryType};
use flatgeobuf::{ColumnType, GeometryType as FgbType, Header, size_prefixed_root_as_feature, size_prefixed_root_as_header};
use std::path::Path;

fn schema(kind: Option<GeometryType>) -> DeclaredSchema {
    DeclaredSchema { name: Some("network".into()), geometry: Some(DeclaredGeometry { kind, ..Default::default() }), ..Default::default() }
}

fn row(geometry: Option<Geometry>, attributes: Vec<FieldValue>) -> Feature {
    Feature { fid: 123, geometry, attributes }
}

fn writer(path: &Path, schema: &DeclaredSchema, index: FlatGeobufIndex) -> FeatureWriter {
    FeatureWriter::create_flatgeobuf(path.to_str().unwrap(), schema, &FlatGeobufWriteOptions { index, ..Default::default() }).unwrap()
}

fn header(data: &[u8]) -> Header<'_> {
    size_prefixed_root_as_header(&data[8..fgb::header_len(data).unwrap()]).unwrap()
}

fn contents(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap()
}

#[test]
fn declared_empty_layer_keeps_native_schema_and_crs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("empty.fgb");
    let mut schema = schema(Some(GeometryType::MultiPolygon));
    let g = schema.geometry.as_mut().unwrap();
    g.z = Dimension::Required;
    g.m = Dimension::Required;
    schema.title = Some("Title".into());
    schema.description = Some("Description".into());
    schema.metadata = Some(r#"{"layer":"test"}"#.into());
    schema.crs = Some(DeclaredCrs {
        authority: Some("TEST".into()),
        code: Some(12),
        code_string: Some("12-A".into()),
        name: Some("CRS test".into()),
        description: Some("full description".into()),
        wkt: Some("WKT text retained verbatim".into()),
    });
    let mut rank = DeclaredField::new("rank", FieldKind::Int16);
    rank.width = Some(5);
    rank.precision = Some(3);
    rank.scale = Some(0);
    rank.nullable = false;
    rank.unique = true;
    rank.primary_key = true;
    rank.title = Some("Rank".into());
    rank.description = Some("Feature rank".into());
    rank.metadata = Some(r#"{"unit":"rank"}"#.into());
    schema.fields = vec![
        rank,
        DeclaredField::new("active", FieldKind::Boolean),
        DeclaredField::new("level", FieldKind::Float32),
        DeclaredField::new("details", FieldKind::Json),
    ];
    writer(&path, &schema, FlatGeobufIndex::Required).finish().unwrap();
    let data = contents(&path);
    let h = header(&data);
    assert_eq!(h.features_count(), 0);
    assert_eq!(h.index_node_size(), 0);
    assert!(h.envelope().is_none());
    assert_eq!(h.geometry_type(), FgbType::MultiPolygon);
    assert!(h.has_z() && h.has_m());
    assert_eq!(h.name(), Some("network"));
    assert_eq!(h.title(), Some("Title"));
    assert_eq!(h.description(), Some("Description"));
    assert_eq!(h.metadata(), Some(r#"{"layer":"test"}"#));
    let cols = h.columns().unwrap();
    assert_eq!(
        cols.iter().map(|c| c.type_()).collect::<Vec<_>>(),
        [ColumnType::Short, ColumnType::Bool, ColumnType::Float, ColumnType::Json]
    );
    let c = cols.get(0);
    assert_eq!(c.name(), "rank");
    assert_eq!((c.width(), c.precision(), c.scale()), (5, 3, 0));
    assert!(!c.nullable() && c.unique() && c.primary_key());
    assert_eq!(c.title(), Some("Rank"));
    assert_eq!(c.description(), Some("Feature rank"));
    assert_eq!(c.metadata(), Some(r#"{"unit":"rank"}"#));
    let c = h.crs().unwrap();
    assert_eq!(c.org(), Some("TEST"));
    assert_eq!(c.code(), 12);
    assert_eq!(c.code_string(), Some("12-A"));
    assert_eq!(c.name(), Some("CRS test"));
    assert_eq!(c.description(), Some("full description"));
    assert_eq!(c.wkt(), Some("WKT text retained verbatim"));
}

#[test]
fn declared_polygon_ordinates_and_native_attributes_are_encoded_exactly() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("polygon.fgb");
    let mut schema = schema(Some(GeometryType::Polygon));
    let g = schema.geometry.as_mut().unwrap();
    g.z = Dimension::Required;
    g.m = Dimension::Required;
    schema.fields = vec![
        DeclaredField::new("rank", FieldKind::Int16),
        DeclaredField::new("level", FieldKind::Float32),
        DeclaredField::new("active", FieldKind::Boolean),
        DeclaredField::new("details", FieldKind::Json),
        DeclaredField::new("whole", FieldKind::UInt64),
        DeclaredField::new("data", FieldKind::Binary),
    ];
    let zm = |x, y, z, m| Coord { x, y, z: Some(z), m: Some(m) };
    let points = vec![zm(-0.0, 0.0, 5.0, -0.0), zm(1.0, 1.0, 6.0, 2.0), zm(1.0, 0.0, 7.0, 3.0), zm(0.0, 0.0, 5.0, 4.0)];
    let geometry = Some(Geometry::polygon(points.clone(), vec![]));
    let attrs = vec![
        FieldValue::Integer(-32768),
        FieldValue::Float(-0.0),
        FieldValue::Boolean(true),
        FieldValue::Text(r#"{ "value": true }"#.into()),
        FieldValue::Integer(i64::MAX),
        FieldValue::Blob(vec![0, 255]),
    ];
    let mut w = writer(&path, &schema, FlatGeobufIndex::Disabled);
    w.write_features(&[row(geometry, attrs.clone())]).unwrap();
    w.finish().unwrap();
    let data = contents(&path);
    let start = fgb::header_len(&data).unwrap();
    let f = size_prefixed_root_as_feature(&data[start..]).unwrap();
    let g = f.geometry().unwrap();
    for (i, p) in points.iter().enumerate() {
        assert_eq!(g.xy().unwrap().get(2 * i).to_bits(), p.x.to_bits());
        assert_eq!(g.xy().unwrap().get(2 * i + 1).to_bits(), p.y.to_bits());
        assert_eq!(g.z().unwrap().get(i).to_bits(), p.z.unwrap().to_bits());
        assert_eq!(g.m().unwrap().get(i).to_bits(), p.m.unwrap().to_bits());
    }
    assert_eq!(g.xy().unwrap().len(), 2 * points.len());
    let (_, h) = fgb::parse_header(&data).unwrap();
    let feature = fgb::decode_feature_exact(&data[start..], &h, 0).unwrap();
    assert_eq!(feature.geometry, Some(Geometry::polygon(points, vec![])));
    assert_eq!(feature.attributes, attrs);
    let FieldValue::Float(x) = feature.attributes[1] else { panic!("expected a Float") };
    assert_eq!(x.to_bits(), (-0.0f64).to_bits());
}

#[test]
fn declared_vertical_ring_appends_closing_vertex() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vertical.fgb");
    let mut schema = schema(Some(GeometryType::Polygon));
    schema.geometry.as_mut().unwrap().z = Dimension::Required;
    let a = Coord::xyz(0.0, 0.0, 1.0);
    let b = Coord::xyz(1.0, 1.0, 1.0);
    let c = Coord::xyz(0.0, 0.0, 0.0);
    let mut w = writer(&path, &schema, FlatGeobufIndex::Disabled);
    w.write_features(&[row(Some(Geometry::polygon(vec![a.clone(), b.clone(), c.clone()], vec![])), vec![])]).unwrap();
    w.finish().unwrap();
    let data = contents(&path);
    let start = fgb::header_len(&data).unwrap();
    let f = size_prefixed_root_as_feature(&data[start..]).unwrap();
    let g = f.geometry().unwrap();
    assert_eq!(g.xy().unwrap().iter().collect::<Vec<_>>(), vec![0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 0.0, 0.0]);
    assert_eq!(g.z().unwrap().iter().collect::<Vec<_>>(), vec![1.0, 1.0, 0.0, 1.0]);
    let (_, h) = fgb::parse_header(&data).unwrap();
    let exact = fgb::decode_feature_exact(&data[start..], &h, 0).unwrap();
    assert_eq!(exact.geometry, Some(Geometry::polygon(vec![a.clone(), b.clone(), c.clone(), a.clone()], vec![])));
    let opened = fgb::parse(&data).unwrap();
    assert_eq!(opened.features[0].geometry, Some(Geometry::polygon(vec![a, b, c], vec![])));
}

#[test]
fn declared_index_policy_preserves_order_or_supports_window_reads() {
    let dir = tempfile::tempdir().unwrap();
    let mut schema = schema(None);
    schema.fields.push(DeclaredField::new("id", FieldKind::Int32));
    let features: Vec<_> =
        [2, 0, 9, 1].into_iter().map(|id| row(Some(Geometry::point(id as f64, 5.0)), vec![FieldValue::Integer(id)])).collect();
    for index in [FlatGeobufIndex::Auto, FlatGeobufIndex::Required, FlatGeobufIndex::Disabled] {
        let path = dir.path().join(format!("{index:?}.fgb"));
        let mut w = writer(&path, &schema, index);
        for part in features.chunks(2) {
            w.write_features(part).unwrap();
        }
        w.finish().unwrap();
        let data = contents(&path);
        let h = header(&data);
        assert_eq!(h.geometry_type(), FgbType::Unknown);
        assert_eq!(h.features_count(), 4);
        if index == FlatGeobufIndex::Disabled {
            assert_eq!(h.index_node_size(), 0);
            let layer = fgb::parse(&data).unwrap();
            let ids: Vec<_> = layer.features.iter().map(|f| f.attributes[0].as_i64().unwrap()).collect();
            assert_eq!(ids, [2, 0, 9, 1]);
        } else {
            assert_eq!(h.index_node_size(), 16);
            let mut input = std::fs::File::open(&path).unwrap();
            let bbox = (8.5, 4.5, 9.5, 5.5);
            let (_, layer) = fgb::read_filtered(&mut input, data.len() as u64, Some(bbox), &|_| Ok(())).unwrap();
            assert_eq!(layer.features.len(), 1);
            assert_eq!(layer.features[0].attributes[0], FieldValue::Integer(9));
        }
    }

    let features = [features[0].clone(), row(None, vec![FieldValue::Integer(3)])];
    for index in [FlatGeobufIndex::Auto, FlatGeobufIndex::Required] {
        let path = dir.path().join(format!("null_{index:?}.fgb"));
        let mut w = writer(&path, &schema, index);
        if index == FlatGeobufIndex::Required {
            assert!(w.write_features(&features).unwrap_err().to_string().contains("no XY bounding box"));
            assert!(w.finish().is_err());
            assert!(!path.exists());
        } else {
            w.write_features(&features).unwrap();
            w.finish().unwrap();
            let data = contents(&path);
            assert_eq!(header(&data).index_node_size(), 0);
            assert_eq!(fgb::parse(&data).unwrap().features[1].geometry, None);
        }
    }
}

#[test]
fn auto_index_writes_input_order_once_index_limit_is_exceeded() {
    let dir = tempfile::tempdir().unwrap();
    let mut schema = schema(Some(GeometryType::Point));
    schema.fields.push(DeclaredField::new("id", FieldKind::Int32));
    let features: Vec<_> =
        [2, 0, 9, 1].into_iter().map(|id| row(Some(Geometry::point(id as f64, 5.0)), vec![FieldValue::Integer(id)])).collect();
    // Enough index bookkeeping for two features, not for three.
    let limits = FlatGeobufWriteLimits { max_index_bytes: 400, ..Default::default() };
    for index in [FlatGeobufIndex::Auto, FlatGeobufIndex::Required] {
        let path = dir.path().join(format!("budget_{index:?}.fgb"));
        let mut w = FeatureWriter::create_flatgeobuf(path.to_str().unwrap(), &schema, &FlatGeobufWriteOptions { index, limits }).unwrap();
        w.write_features(&features[..2]).unwrap();
        if index == FlatGeobufIndex::Required {
            assert!(matches!(w.write_features(&features[2..]), Err(Error::ResourceLimit(_))));
            assert!(w.finish().is_err());
            assert!(!path.exists());
        } else {
            w.write_features(&features[2..]).unwrap();
            w.finish().unwrap();
            let data = contents(&path);
            assert_eq!(header(&data).index_node_size(), 0);
            let ids: Vec<_> = fgb::parse(&data).unwrap().features.iter().map(|f| f.attributes[0].as_i64().unwrap()).collect();
            assert_eq!(ids, [2, 0, 9, 1]);
        }
    }
}

#[cfg(unix)]
#[test]
fn writer_keeps_a_symlink_to_a_missing_file_and_writes_its_target() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("new.fgb");
    let link = dir.path().join("out.fgb");
    std::os::unix::fs::symlink("new.fgb", &link).unwrap();
    let f = row(Some(Geometry::point(1.0, 2.0)), vec![]);
    let mut w = writer(&link, &schema(Some(GeometryType::Point)), FlatGeobufIndex::Auto);
    w.write_features(std::slice::from_ref(&f)).unwrap();
    w.finish().unwrap();
    assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
    assert_eq!(header(&contents(&target)).features_count(), 1);

    // The inferred writer follows the same link.
    std::fs::remove_file(&target).unwrap();
    let mut layer = crate::Layer::new("points");
    layer.push(f);
    let mut w = FeatureWriter::create(link.to_str().unwrap(), &layer, None, &Default::default()).unwrap();
    w.write(&layer).unwrap();
    w.finish().unwrap();
    assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
    assert_eq!(header(&contents(&target)).features_count(), 1);
}

#[test]
fn declared_writer_refuses_lossy_values_and_dimensions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("invalid.fgb");
    let expect = |schema: &DeclaredSchema, feature, reason| {
        let mut w = writer(&path, schema, FlatGeobufIndex::Disabled);
        let error = w.write_features(&[feature]).unwrap_err().to_string();
        assert!(error.contains(reason), "{error}");
        assert!(w.finish().is_err());
        assert!(!path.exists());
    };
    let mut schema = schema(Some(GeometryType::Point));
    schema.geometry.as_mut().unwrap().m = Dimension::Required;
    schema.geometry.as_mut().unwrap().nullable = false;
    let mut rank = DeclaredField::new("rank", FieldKind::Int16);
    rank.nullable = false;
    schema.fields = vec![rank, DeclaredField::new("value", FieldKind::Float32)];
    let geometry = Some(Geometry::Point(Coord { m: Some(3.0), ..Coord::xy(1.0, 2.0) }));
    let make = |rank, x| row(geometry.clone(), vec![rank, FieldValue::Float(x)]);
    expect(&schema, make(FieldValue::Integer(32768), 1.0), "Int16");
    expect(&schema, make(FieldValue::Float(1.0), 1.0), "Int16");
    expect(&schema, make(FieldValue::Integer(1), 0.1), "Float32");
    expect(&schema, make(FieldValue::Null, 1.0), "is not nullable");
    expect(&schema, row(None, vec![FieldValue::Integer(1), FieldValue::Null]), "null geometry");
    expect(&schema, row(Some(Geometry::point(1.0, 2.0)), vec![FieldValue::Integer(1), FieldValue::Null]), "Z/M presence");
    expect(&schema, row(Some(Geometry::point_z(1.0, 2.0, 4.0)), vec![FieldValue::Integer(1), FieldValue::Null]), "Z/M presence");
    expect(&schema, row(geometry.clone(), vec![]), "expected 2 attributes");
    expect(&schema, row(Some(Geometry::MultiPoint(vec![])), vec![FieldValue::Integer(1), FieldValue::Null]), "geometry type");
    assert!(
        FeatureWriter::create_flatgeobuf(
            path.to_str().unwrap(),
            &DeclaredSchema { geometry: Some(DeclaredGeometry { m: Dimension::Optional, ..Default::default() }), ..Default::default() },
            &Default::default()
        )
        .is_err()
    );
}

#[test]
fn fixed_limits_refuse_before_publication_and_temporary_files_are_private() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("limits.fgb");
    let old_spool = dir.path().join("limits.fgb.terrio-features");
    std::fs::write(&path, b"previous file").unwrap();
    std::fs::write(&old_spool, b"unrelated adjacent file").unwrap();
    let schema = schema(Some(GeometryType::Point));
    let f = row(Some(Geometry::point(0.0, 0.0)), vec![]);
    let path_str = path.to_str().unwrap();
    let default = FlatGeobufWriteLimits::default();
    for limits in [
        FlatGeobufWriteLimits { max_features: 0, ..default },
        FlatGeobufWriteLimits { max_feature_bytes: 128, ..default },
        FlatGeobufWriteLimits { max_index_bytes: 0, ..default },
        FlatGeobufWriteLimits { max_spool_bytes: 0, ..default },
    ] {
        let mut w =
            FeatureWriter::create_flatgeobuf(path_str, &schema, &FlatGeobufWriteOptions { index: FlatGeobufIndex::Required, limits })
                .unwrap();
        assert!(matches!(w.write_features(std::slice::from_ref(&f)), Err(Error::ResourceLimit(_))));
        assert!(w.finish().is_err());
        assert_eq!(contents(&path), b"previous file");
        assert_eq!(contents(&old_spool), b"unrelated adjacent file");
        assert_eq!(dir.path().read_dir().unwrap().count(), 2);
    }

    let mut w = FeatureWriter::create_flatgeobuf(
        path_str,
        &schema,
        &FlatGeobufWriteOptions { index: FlatGeobufIndex::Disabled, limits: FlatGeobufWriteLimits { max_index_bytes: 0, ..default } },
    )
    .unwrap();
    let mut concurrent = writer(&path, &schema, FlatGeobufIndex::Disabled);
    concurrent.write_features(std::slice::from_ref(&f)).unwrap();
    w.write_features(&[f.clone(), f]).unwrap();
    assert_eq!(contents(&path), b"previous file");
    drop(concurrent);
    w.finish().unwrap();
    assert_eq!(header(&contents(&path)).features_count(), 2);
    assert_eq!(dir.path().read_dir().unwrap().count(), 2);

    let original = contents(&path);
    let empty = FeatureWriter::create_flatgeobuf(
        path_str,
        &schema,
        &FlatGeobufWriteOptions { limits: FlatGeobufWriteLimits { max_spool_bytes: 0, ..default }, ..Default::default() },
    )
    .unwrap();
    assert!(matches!(empty.finish(), Err(Error::ResourceLimit(_))));
    assert_eq!(contents(&path), original);
    // Publication failure also drops its stage file.
    let blocked = dir.path().join("blocked.fgb");
    std::fs::create_dir(&blocked).unwrap();
    assert!(writer(&blocked, &schema, FlatGeobufIndex::Disabled).finish().is_err());
    assert_eq!(dir.path().read_dir().unwrap().count(), 3);
}

#[test]
fn declared_writer_keeps_z_and_m_independently_in_collection_parts() {
    let dir = tempfile::tempdir().unwrap();
    for (has_z, has_m) in [(false, false), (true, false), (false, true), (true, true)] {
        let path = dir.path().join(format!("collection_{has_z}_{has_m}.fgb"));
        let mut s = schema(Some(GeometryType::GeometryCollection));
        let g = s.geometry.as_mut().unwrap();
        g.z = if has_z { Dimension::Required } else { Dimension::Absent };
        g.m = if has_m { Dimension::Required } else { Dimension::Absent };
        let coord = Coord { x: 1.0, y: 2.0, z: has_z.then_some(3.0), m: has_m.then_some(4.0) };
        let g = Geometry::GeometryCollection(vec![Geometry::Point(coord)]);
        let mut w = writer(&path, &s, FlatGeobufIndex::Disabled);
        w.write_features(&[row(Some(g.clone()), vec![])]).unwrap();
        w.finish().unwrap();
        let data = contents(&path);
        let h = header(&data);
        assert_eq!((h.has_z(), h.has_m()), (has_z, has_m));
        assert_eq!(fgb::parse(&data).unwrap().features[0].geometry, Some(g));
    }
}

#[test]
fn declared_layer_chunks_must_keep_their_field_names_order_and_types() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chunk.fgb");
    let mut s = schema(None);
    s.fields.push(DeclaredField::new("first", FieldKind::Int16));
    s.fields.push(DeclaredField::new("second", FieldKind::Int16));
    let mut chunk = crate::Layer::new("chunk");
    chunk.add_field(crate::FieldDef::new("second", crate::FieldType::Integer));
    chunk.add_field(crate::FieldDef::new("first", crate::FieldType::Integer));
    chunk.push(row(None, vec![FieldValue::Integer(1), FieldValue::Integer(2)]));
    let mut w = writer(&path, &s, FlatGeobufIndex::Disabled);
    assert!(w.write(&chunk).unwrap_err().to_string().contains("field names, order or types"));
    assert!(w.finish().is_err());
    assert!(!path.exists());
}

#[test]
fn inferred_stream_writer_preserves_m_across_schema_upgrade_chunks() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stream_m_upgrade.fgb");

    let mut template = crate::Layer::new("pts");
    template.geom_type = Some(GeometryType::Point);

    let mut chunk1 = template.clone();
    chunk1.push(row(Some(Geometry::Point(Coord::xy(1.0, 2.0))), vec![]));

    let mut chunk2 = template.clone();
    chunk2.push(row(Some(Geometry::Point(Coord { x: 3.0, y: 4.0, z: Some(5.0), m: Some(42.5) })), vec![]));

    // Confirm `same_encoding` detects the XY -> XYZM dimension upgrade between chunks.
    let mut prof1 = crate::stream::LayerProfile::new(&template);
    prof1.add(&chunk1.features);
    let enc1 = fgb::FgbEncoder::new(&template, &prof1);
    let mut prof2 = prof1.clone();
    prof2.add(&chunk2.features);
    let enc2 = fgb::FgbEncoder::new(&template, &prof2);
    assert!(!enc1.same_encoding(&enc2));

    let mut w = FeatureWriter::create(path.to_str().unwrap(), &template, None, &Default::default()).unwrap();
    w.write(&chunk1).unwrap();
    w.write(&chunk2).unwrap();
    w.finish().unwrap();

    let data = contents(&path);
    let h = header(&data);
    assert!(h.has_z());
    assert!(h.has_m());
    let parsed = fgb::parse(&data).unwrap();
    assert_eq!(parsed.features.len(), 2);
    let (mut saw_upgraded_xy, mut saw_xyzm) = (false, false);
    for feat in &parsed.features {
        if let Some(Geometry::Point(c)) = &feat.geometry {
            if (c.x - 1.0).abs() < 1e-9 && (c.y - 2.0).abs() < 1e-9 {
                // Known limitation (#1739): inferred FlatGeobuf writes a single header-level
                // `has_z`/`has_m`, zero-filling earlier XY coordinates when a later chunk upgrades
                // the layer to XYZM (matching existing `has_z` and OGR FlatGeobuf behavior).
                assert_eq!((c.z, c.m), (Some(0.0), Some(0.0)));
                saw_upgraded_xy = true;
            } else if (c.x - 3.0).abs() < 1e-9 && (c.y - 4.0).abs() < 1e-9 {
                assert_eq!((c.z, c.m), (Some(5.0), Some(42.5)));
                saw_xyzm = true;
            }
        }
    }
    assert!(saw_upgraded_xy && saw_xyzm, "expected both streamed features in {:?}", parsed.features);
}

/// Points scattered so that their Hilbert order differs from the order they come in.
fn scattered(n: i64) -> crate::Layer {
    let mut layer = crate::Layer::new("pts").with_epsg(4326);
    layer.add_field(crate::FieldDef::new("i", crate::FieldType::Integer));
    for i in 0..n {
        let (x, y) = ((i * 37) % 101, (i * 53) % 97);
        layer.push(row(Some(Geometry::Point(Coord::xy(x as f64, y as f64))), vec![FieldValue::Integer(i)]));
    }
    layer
}

fn order(data: &[u8]) -> Vec<i64> {
    let layer = fgb::parse(data).unwrap();
    layer
        .features
        .iter()
        .map(|f| match f.attributes[0] {
            FieldValue::Integer(i) => i,
            ref v => panic!("{v:?}"),
        })
        .collect()
}

/// GDAL 3.13.3's FlatGeobuf layer creation options: `SPATIAL_INDEX=NO` declares an index node size of 0 and
/// keeps the input order, `TITLE` and `DESCRIPTION` fill the header, and a streamed write is the whole write.
#[test]
fn layer_creation_options_set_the_index_title_and_description_whole_and_streamed() {
    let dir = tempfile::tempdir().unwrap();
    let layer = scattered(200);
    let input: Vec<i64> = (0..200).collect();
    for (k, (lco, indexed, title, description)) in [
        (vec![], true, None, None),
        (vec![("SPATIAL_INDEX", "NO")], false, None, None),
        (vec![("TITLE", "Rivers"), ("DESCRIPTION", "Main rivers")], true, Some("Rivers"), Some("Main rivers")),
        (vec![("spatial_index", "no"), ("Title", "T"), ("DESCRIPTION", "")], false, Some("T"), None),
    ]
    .into_iter()
    .enumerate()
    {
        let mut options = crate::VectorWriteOptions::default();
        options.set_creation_options("a.fgb", lco).unwrap();
        let whole = dir.path().join(format!("whole{k}.fgb"));
        crate::write_vector(std::slice::from_ref(&layer), whole.to_str().unwrap(), &options).unwrap();
        let streamed = dir.path().join(format!("streamed{k}.fgb"));
        let mut w = FeatureWriter::create(streamed.to_str().unwrap(), &layer, None, &options).unwrap();
        for chunk in layer.features.chunks(64) {
            let mut part = layer.clone();
            part.features = chunk.to_vec();
            w.write(&part).unwrap();
        }
        w.finish().unwrap();
        let (whole, streamed) = (contents(&whole), contents(&streamed));
        assert_eq!(whole, streamed, "case {k}");
        let h = header(&whole);
        assert_eq!(h.index_node_size(), if indexed { 16 } else { 0 }, "case {k}");
        assert_eq!((h.title(), h.description()), (title, description), "case {k}");
        assert_eq!(h.features_count(), 200);
        let got = order(&whole);
        assert_eq!(got == input, !indexed, "case {k}: {got:?}");
        let mut sorted = got;
        sorted.sort();
        assert_eq!(sorted, input, "case {k}");
    }
}

/// Chunks that widen the layer from XY to XYZM make the streamed writer re-encode the runs it
/// spooled earlier; with `SPATIAL_INDEX=NO` the features keep the input order and the file equals
/// the whole write.
#[test]
fn layer_creation_options_without_an_index_survive_a_schema_upgrade_while_streaming() {
    let dir = tempfile::tempdir().unwrap();
    let mut layer = scattered(300);
    for f in &mut layer.features[100..200] {
        if let Some(Geometry::Point(c)) = &mut f.geometry {
            (c.z, c.m) = (Some(c.x + c.y), Some(c.x * 2.0));
        }
    }
    let input: Vec<i64> = (0..300).collect();
    for (k, spatial_index) in ["NO", "YES"].into_iter().enumerate() {
        let mut options = crate::VectorWriteOptions::default();
        options.set_creation_options("a.fgb", [("SPATIAL_INDEX", spatial_index)]).unwrap();
        let whole = dir.path().join(format!("whole{k}.fgb"));
        crate::write_vector(std::slice::from_ref(&layer), whole.to_str().unwrap(), &options).unwrap();
        let streamed = dir.path().join(format!("streamed{k}.fgb"));
        let mut w = FeatureWriter::create(streamed.to_str().unwrap(), &layer, None, &options).unwrap();
        for chunk in layer.features.chunks(100) {
            let mut part = layer.clone();
            part.features = chunk.to_vec();
            w.write(&part).unwrap();
        }
        w.finish().unwrap();
        let (whole, streamed) = (contents(&whole), contents(&streamed));
        assert_eq!(whole, streamed, "SPATIAL_INDEX={spatial_index}");
        let h = header(&streamed);
        assert!(h.has_z() && h.has_m());
        assert_eq!(h.index_node_size(), if k == 0 { 0 } else { 16 });
        assert_eq!(order(&streamed) == input, k == 0, "SPATIAL_INDEX={spatial_index}");
        let parsed = fgb::parse(&streamed).unwrap();
        let by_id = |i: i64| parsed.features.iter().find(|f| f.attributes[0] == FieldValue::Integer(i)).unwrap();
        match (&by_id(150).geometry, &by_id(250).geometry) {
            (Some(Geometry::Point(upgraded)), Some(Geometry::Point(xy))) => {
                assert_eq!((upgraded.z, upgraded.m), (Some(upgraded.x + upgraded.y), Some(upgraded.x * 2.0)));
                assert_eq!((xy.z, xy.m), (Some(0.0), Some(0.0)));
            }
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn layer_creation_options_refuse_bad_values_and_other_outputs() {
    let mut options = crate::VectorWriteOptions::default();
    assert!(options.set_creation_options("a.fgb", [("SPATIAL_INDEX", "MAYBE")]).is_err());
    assert!(options.set_creation_options("a.fgb", [("SPATIAL_INDEX", "NO"), ("spatial_index", "YES")]).is_err());
    assert!(options.set_creation_options("a.fgb", [("TEMPORARY_DIR", "/tmp")]).is_err());
    assert!(options.set_creation_options("a.csv", [("SPATIAL_INDEX", "NO")]).is_err());
    assert!(options.flatgeobuf == Default::default(), "a refused set leaves the options as they were");
    options.set_creation_options("a.fgb", [("TITLE", "t")]).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let csv = dir.path().join("a.csv");
    let err = crate::write_vector(&[scattered(3)], csv.to_str().unwrap(), &options).unwrap_err();
    assert!(err.to_string().contains("FlatGeobuf write options"), "{err}");
}

/// A file written without an index reads from a URL, whole and with a bounding box, as it does
/// from disk: the bounding box is applied to the features read in order.
#[cfg(remote)]
#[test]
fn flatgeobuf_without_an_index_reads_remotely_with_and_without_a_bbox() {
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("flat.fgb");
    let mut options = crate::VectorWriteOptions::default();
    options.set_creation_options("a.fgb", [("SPATIAL_INDEX", "NO")]).unwrap();
    crate::write_vector(&[scattered(3000)], local.to_str().unwrap(), &options).unwrap();
    let bytes = contents(&local);
    assert_eq!(header(&bytes).index_node_size(), 0);
    let (base, _) = crate::http::test_server(bytes);
    for (k, spatial_filter) in [None, Some((10.0, 10.0, 40.0, 30.0))].into_iter().enumerate() {
        let open = crate::VectorOpenOptions { spatial_filter, ..Default::default() };
        let want = crate::open_vector(local.to_str().unwrap(), &open).unwrap();
        let got = crate::open_vector(&format!("{base}/{k}/flat.fgb"), &open).unwrap();
        let (want, got) = (&want.layers[0], &got.layers[0]);
        assert!(!want.features.is_empty() && (k == 0 || want.features.len() < 3000));
        assert_eq!(want.features.len(), got.features.len(), "{k}");
        for (a, b) in want.features.iter().zip(&got.features) {
            assert_eq!((&a.attributes, &a.geometry), (&b.attributes, &b.geometry), "{k}");
        }
    }
}
