use terrio::ops::sql::query;
use terrio::vector::{Coord, Feature, FieldDef, FieldType, FieldValue as V, Geometry, Layer};

fn data() -> Vec<Layer> {
    let mut a = Layer::new("cities");
    a.crs = Some(terrio::vector::Crs::new().with_epsg(4326));
    for (n, t) in [("name", FieldType::Text), ("key", FieldType::Integer), ("pop", FieldType::Integer)] {
        a.schema.add_field(FieldDef::new(n, t));
    }
    for (i, (name, key, pop)) in
        [("A", V::Integer(1), V::Integer(5)), ("a", V::Integer(1), V::Integer(9)), ("B", V::Integer(2), V::Null), ("C", V::Null, V::Null)]
            .into_iter()
            .enumerate()
    {
        a.features.push(Feature {
            fid: i as u64 + 10,
            geometry: Some(Geometry::Point(Coord::xy(i as f64, 0.))),
            attributes: vec![V::Text(name.into()), key, pop],
        });
    }
    let mut b = Layer::new("nations");
    b.schema.add_field(FieldDef::new("id", FieldType::Integer));
    b.schema.add_field(FieldDef::new("name", FieldType::Text));
    for (id, name) in [(V::Integer(1), "first"), (V::Integer(1), "duplicate"), (V::Null, "null key")] {
        b.features.push(Feature { fid: 0, geometry: None, attributes: vec![id, V::Text(name.into())] });
    }
    vec![a, b]
}
#[test]
fn expressions_keep_geometry_types_and_nulls() {
    let layers = data();
    let out = query(
        &layers,
        "SELECT c.name, c.pop*2 AS doubled, pop/2 AS half, pop>6 AS large, 1.0+pop AS real FROM cities c ORDER BY pop DESC LIMIT 3",
    )
    .unwrap();
    assert_eq!(out.features.len(), 3);
    assert_eq!(out.features[0].fid, 11);
    assert_eq!(out.features[0].attributes, vec![V::Text("a".into()), V::Integer(18), V::Integer(4), V::Integer(1), V::Float(10.)]);
    assert_eq!(out.features[2].attributes[1], V::Null);
    assert!(out.features[0].geometry.is_some());
    assert_eq!(out.crs_epsg(), layers[0].crs_epsg());
    assert_eq!(out.schema.fields()[4].field_type, FieldType::Float);
    let empty = query(&layers, "SELECT pop*2 AS doubled FROM cities WHERE pop<0").unwrap();
    assert_eq!(empty.schema.fields()[0].field_type, FieldType::Integer);
    assert!(query(&layers, "SELECT name*2 FROM cities").is_err());
}
#[test]
fn distinct_and_summaries_discard_geometry() {
    let layers = data();
    let out = query(&layers, "SELECT DISTINCT key FROM cities ORDER BY key DESC LIMIT 2").unwrap();
    assert_eq!(out.features.iter().map(|f| f.attributes[0].clone()).collect::<Vec<_>>(), vec![V::Integer(2), V::Integer(1)]);
    assert!(out.features.iter().all(|f| f.geometry.is_none()));
    assert!(out.crs.is_none());
    let out = query(&layers, "SELECT COUNT(*) AS n, COUNT(pop), COUNT(DISTINCT key), SUM(pop), AVG(pop), MIN(name), MAX(pop) FROM cities")
        .unwrap();
    assert_eq!(
        out.features[0].attributes,
        vec![V::Integer(4), V::Integer(2), V::Integer(2), V::Integer(14), V::Float(7.), V::Text("A".into()), V::Integer(9)]
    );
    let empty = query(&layers, "SELECT COUNT(*),SUM(pop),AVG(pop),MIN(pop) FROM cities WHERE pop<0").unwrap();
    assert_eq!(empty.features[0].attributes, vec![V::Integer(0), V::Null, V::Null, V::Null]);
    for q in [
        "SELECT COUNT(*),name FROM cities",
        "SELECT SUM(name) FROM cities",
        "SELECT SUM(pop+1) FROM cities",
        "SELECT DISTINCT name,key FROM cities",
    ] {
        assert!(query(&layers, q).is_err(), "{q}");
    }
}
#[test]
fn ogr_join_uses_first_match_and_null_fills_missing_and_null_keys() {
    let layers = data();
    let out = query(
        &layers,
        "SELECT c.*, n.name AS nation, n.id+pop AS adjusted FROM cities AS c LEFT JOIN nations AS n ON c.key=n.id ORDER BY pop DESC",
    )
    .unwrap();
    assert_eq!(out.features.len(), 4);
    assert_eq!(out.features[0].attributes[3], V::Text("first".into()));
    assert_eq!(out.features[0].attributes[4], V::Integer(10));
    assert!(out.features[2..].iter().all(|f| f.attributes[3] == V::Null));
    assert!(out.features.iter().all(|f| f.geometry.is_some()));
    assert!(query(&layers, "SELECT n.name FROM cities c LEFT JOIN nations n ON c.key=n.id WHERE n.id=1").is_err());
    assert!(query(&layers, "SELECT n.name FROM cities c LEFT JOIN nations n ON c.key=n.id ORDER BY n.id").is_err());
}
#[test]
fn safe_integer_edges() {
    let out = query(
        &data(),
        "SELECT (-9223372036854775807-1)/-1 AS a, (-9223372036854775807-1)%-1 AS b, -(-9223372036854775807-1) AS c FROM cities LIMIT 1",
    )
    .unwrap();
    assert_eq!(out.features[0].attributes, vec![V::Null, V::Null, V::Null]);
}

#[test]
fn qualified_fid_and_independent_joins() {
    let out = query(&data(), "SELECT c.FID+1 AS id, a.name AS first, b.name AS second FROM cities c LEFT JOIN nations a ON c.key=a.id LEFT JOIN nations b ON c.key=b.id LIMIT 1").unwrap();
    assert_eq!(out.features[0].attributes, vec![V::Integer(11), V::Text("first".into()), V::Text("first".into())]);
    assert!(query(&data(), "SELECT b.name FROM cities c LEFT JOIN nations a ON c.key=a.id LEFT JOIN nations b ON a.id=b.id").is_err());
}

#[test]
fn binary_values_are_not_confused_with_null() {
    let mut l = Layer::new("binary");
    l.schema.add_field(FieldDef::new("payload", FieldType::Blob));
    for value in [V::Blob(vec![1]), V::Blob(vec![2]), V::Blob(vec![1]), V::Null] {
        l.features.push(Feature { fid: 0, geometry: None, attributes: vec![value] });
    }
    let out = query(std::slice::from_ref(&l), "SELECT DISTINCT payload FROM binary").unwrap();
    assert_eq!(out.features.len(), 3);
    let out = query(&[l], "SELECT COUNT(payload) AS n,COUNT(DISTINCT payload) AS kinds FROM binary").unwrap();
    assert_eq!(out.features[0].attributes, vec![V::Integer(3), V::Integer(2)]);
}

#[test]
fn null_literal_has_ogr_string_type() {
    let out = query(&data(), "SELECT NULL AS missing FROM cities LIMIT 1").unwrap();
    assert_eq!(out.schema.fields()[0].field_type, FieldType::Text);
    assert_eq!(out.features[0].attributes, vec![V::Null]);
    assert!(query(&data(), "SELECT 1+NULL FROM cities").is_err());
}

#[test]
fn string_equality_and_ordering_follow_ogr_operator_rules() {
    let out=query(&data(),"SELECT name='A' AS equal, name IN ('A') AS member, name<='A' AS ordered, name BETWEEN 'A' AND 'A' AS range FROM cities WHERE name='a' ORDER BY name DESC LIMIT 1").unwrap();
    assert_eq!(out.features[0].attributes, vec![V::Integer(1), V::Integer(1), V::Integer(1), V::Integer(1)]);
}

#[test]
fn indexed_joins_preserve_text_numeric_precision_and_first_match_semantics() {
    let mut lhs = Layer::new("left_table");
    let mut rhs = Layer::new("right_table");
    for l in [&mut lhs, &mut rhs] {
        l.schema.add_field(FieldDef::new("key", FieldType::Text));
    }
    rhs.schema.add_field(FieldDef::new("value", FieldType::Text));
    let keys = [V::Integer(9_007_199_254_740_993), V::Text("01".into()), V::Text("ALPHA".into()), V::Float(f64::NAN)];
    for key in keys {
        lhs.features.push(Feature { fid: 0, geometry: None, attributes: vec![key] });
    }
    for (key, name) in [
        (V::Integer(9_007_199_254_740_992), "exact other integer"),
        (V::Float(9_007_199_254_740_992.), "float coercion"),
        (V::Integer(9_007_199_254_740_993), "exact integer later"),
        (V::Integer(1), "numeric first"),
        (V::Text("01".into()), "text later"),
        (V::Text("alpha".into()), "case first"),
        (V::Text("ALPHA".into()), "case later"),
        (V::Float(f64::NAN), "nan"),
    ] {
        rhs.features.push(Feature { fid: 0, geometry: None, attributes: vec![key, V::Text(name.into())] });
    }
    let out = query(&[lhs, rhs], "SELECT b.value FROM left_table a LEFT JOIN right_table b ON a.key=b.key").unwrap();
    assert_eq!(
        out.features.iter().map(|f| f.attributes[0].clone()).collect::<Vec<_>>(),
        vec![V::Text("float coercion".into()), V::Text("numeric first".into()), V::Text("case first".into()), V::Null]
    );
}

#[test]
fn integer_summary_overflow_is_reported_instead_of_wrapping() {
    let mut l = Layer::new("numbers");
    l.schema.add_field(FieldDef::new("n", FieldType::Integer));
    for n in [i64::MAX, 1] {
        l.features.push(Feature { fid: 0, geometry: None, attributes: vec![V::Integer(n)] });
    }
    let error = query(&[l], "SELECT SUM(n) FROM numbers").unwrap_err();
    assert!(error.to_string().contains("SUM exceeds"));
}

#[test]
fn sum_respects_the_declared_numeric_field_type() {
    let mut l = Layer::new("numbers");
    l.schema.add_field(FieldDef::new("n", FieldType::Float));
    for n in [V::Integer(i64::MAX), V::Integer(1)] {
        l.features.push(Feature { fid: 0, geometry: None, attributes: vec![n] });
    }
    let out = query(std::slice::from_ref(&l), "SELECT SUM(n) FROM numbers").unwrap();
    assert_eq!(out.schema.fields()[0].field_type, FieldType::Float);
    assert!(matches!(out.features[0].attributes[0], V::Float(_)));
    let mut integers = Layer::new("integers");
    integers.schema.add_field(FieldDef::new("n", FieldType::Integer));
    integers.features.push(Feature { fid: 0, geometry: None, attributes: vec![V::Float(1.5)] });
    assert!(query(&[integers], "SELECT SUM(n) FROM integers").unwrap_err().to_string().contains("integer field type"));
}

#[test]
fn malformed_numeric_summary_values_report_errors() {
    let mut l = Layer::new("numbers");
    l.schema.add_field(FieldDef::new("n", FieldType::Float));
    l.features.push(Feature { fid: 0, geometry: None, attributes: vec![V::Text("invalid".into())] });
    for q in ["SELECT SUM(n) FROM numbers", "SELECT AVG(n) FROM numbers"] {
        assert!(query(std::slice::from_ref(&l), q).unwrap_err().to_string().contains("numeric field type"));
    }
}

#[test]
fn grouped_summaries_filter_nulls_order_and_limit_results() {
    let out = query(
        &data(),
        "SELECT key, COUNT(*) AS n, COUNT(pop) AS valid, SUM(pop) AS total, AVG(pop) AS mean FROM cities GROUP BY key ORDER BY key",
    )
    .unwrap();
    assert_eq!(out.features.len(), 3);
    assert_eq!(out.features[0].attributes, vec![V::Null, V::Integer(1), V::Integer(0), V::Null, V::Null]);
    assert_eq!(out.features[1].attributes, vec![V::Integer(1), V::Integer(2), V::Integer(2), V::Integer(14), V::Float(7.)]);
    assert!(out.features.iter().all(|f| f.geometry.is_none()));
    assert!(out.crs.is_none());
    let top = query(&data(), "SELECT c.key AS k, SUM(pop) AS total FROM cities c WHERE pop>0 GROUP BY c.key ORDER BY total DESC LIMIT 1")
        .unwrap();
    assert_eq!(top.features[0].attributes, vec![V::Integer(1), V::Integer(14)]);
    assert!(query(&data(), "SELECT COUNT(*) FROM cities WHERE pop<0 GROUP BY key").unwrap().features.is_empty());
    assert!(query(&data(), "SELECT COUNT(*) FROM cities GROUP BY key LIMIT 0").unwrap().features.is_empty());
    let distinct = query(&data(), "SELECT key,COUNT(DISTINCT name) AS n FROM cities GROUP BY key ORDER BY key").unwrap();
    assert_eq!(
        distinct.features.iter().map(|f| f.attributes[1].clone()).collect::<Vec<_>>(),
        vec![V::Integer(1), V::Integer(2), V::Integer(1)]
    );
    let unordered = query(&data(), "SELECT key,COUNT(*) AS n FROM cities GROUP BY key").unwrap();
    assert_eq!(unordered.features.iter().map(|f| f.attributes[0].clone()).collect::<Vec<_>>(), vec![V::Integer(1), V::Integer(2), V::Null]);
    let multiple = query(&data(), "SELECT name, key, COUNT(*) FROM cities GROUP BY name,key ORDER BY name").unwrap();
    assert_eq!(multiple.features.len(), 4); // SQLite grouping is case-sensitive.
    for q in [
        "SELECT name,COUNT(*) FROM cities GROUP BY key",
        "SELECT * FROM cities GROUP BY key",
        "SELECT COUNT(*) FROM cities GROUP BY missing",
        "SELECT key,COUNT(*) FROM cities GROUP BY key HAVING COUNT(*)>1",
        "SELECT key,COUNT(*) FROM cities GROUP BY key ORDER BY pop",
    ] {
        assert!(query(&data(), q).is_err(), "{q}");
    }
}

#[test]
fn spatial_sql_evaluates_nested_geometry_and_predicates() {
    let layers = data();
    #[cfg(feature = "vector-ops")]
    {
        let out = query(&layers, "SELECT name,ST_Area(geometry) AS area, ST_Length(geometry) AS length, ST_Intersects(geometry,ST_Buffer(geometry,1)) AS inside FROM cities WHERE ST_Area(geometry)=0 LIMIT 1").unwrap();
        assert_eq!(out.features[0].attributes, vec![V::Text("A".into()), V::Float(0.), V::Float(0.), V::Integer(1)]);
        let joined = query(
            &layers,
            "SELECT ST_Area(ST_Buffer(c.geometry,1)) AS area,n.name AS nation FROM cities c LEFT JOIN nations n ON c.key=n.id LIMIT 1",
        )
        .unwrap();
        assert!(matches!(joined.features[0].attributes[0], V::Float(area) if area>3.));
        assert_eq!(joined.features[0].attributes[1], V::Text("first".into()));
        let centroid = query(&layers, "SELECT ST_Centroid(ST_Buffer(c.geometry,1)) AS shape FROM cities c LIMIT 1").unwrap();
        assert!(centroid.schema.is_empty());
        let Some(Geometry::Point(p)) = &centroid.features[0].geometry else { panic!("expected centroid point") };
        assert!(p.x.abs() < 1e-12 && p.y.abs() < 1e-12);
    }
    let length_out = query(&layers, "SELECT name, ST_Length(geometry) AS length FROM cities LIMIT 1").unwrap();
    assert_eq!(length_out.features[0].attributes, vec![V::Text("A".into()), V::Float(0.)]);
    let transformed = query(&layers, "SELECT name, ST_Transform(geometry,3857) AS shape FROM cities WHERE FID=11").unwrap();
    let Some(Geometry::Point(p)) = &transformed.features[0].geometry else { panic!("expected transformed point") };
    assert!((p.x - 111319.49079327357).abs() < 1e-8);
    assert_eq!(transformed.crs_epsg(), Some(3857));
    let nested = query(&layers, "SELECT ST_Transform(ST_Transform(geometry,3857),4326) FROM cities WHERE FID=11").unwrap();
    let Some(Geometry::Point(p)) = &nested.features[0].geometry else { panic!("expected point") };
    assert!((p.x - 1.).abs() < 1e-12);
    #[cfg(feature = "vector-ops")]
    {
        let empty_buffer = query(&layers, "SELECT ST_Buffer(geometry,0) FROM cities LIMIT 1").unwrap();
        assert!(empty_buffer.features[0].geometry.is_none());
    }
    let mut elevated = layers.clone();
    elevated[0].features[0].geometry = Some(Geometry::Point(Coord::xyz(1., 0., 32.)));
    let out = query(&elevated, "SELECT ST_Transform(geometry,3857) FROM cities LIMIT 1").unwrap();
    assert_eq!(out.features[0].geometry.as_ref().unwrap().all_coords()[0].z, Some(32.));
    #[cfg(feature = "vector-ops")]
    {
        assert_eq!(query(&layers, "SELECT name FROM cities WHERE ST_Intersects(geometry,NULL)").unwrap().features.len(), 4);
        assert!(query(&layers, "SELECT name FROM cities WHERE ST_Intersects(geometry,NULL)=1").unwrap().features.is_empty());
        let mut nulls = layers.clone();
        nulls[0].features[0].geometry = None;
        let out = query(&nulls, "SELECT ST_Area(geometry), ST_Intersects(geometry,geometry),ST_Area(NULL) FROM cities LIMIT 1").unwrap();
        assert_eq!(out.features[0].attributes, vec![V::Null, V::Integer(-1), V::Null]);
    }
    #[cfg(not(feature = "vector-ops"))]
    for q in [
        "SELECT ST_Area(geometry) FROM cities",
        "SELECT ST_Centroid(geometry) FROM cities",
        "SELECT ST_Intersects(geometry, geometry) FROM cities",
        "SELECT ST_Buffer(geometry, 1) FROM cities",
    ] {
        let err = query(&layers, q).unwrap_err();
        assert!(err.to_string().contains("built without the `vector-ops` feature"), "{q}: {err}");
    }
    for q in [
        "SELECT ST_Area(pop) FROM cities",
        "SELECT ST_Area(geometry,1) FROM cities",
        "SELECT ST_Transform(geometry,pop) FROM cities",
        "SELECT ST_Transform(geometry,99999999) FROM cities",
        "SELECT ST_Buffer(geometry,1),ST_Centroid(geometry) FROM cities",
        "SELECT unknown(geometry) FROM cities",
    ] {
        assert!(query(&layers, q).is_err(), "{q}");
    }
}

#[test]
fn geometry_is_rejected_in_scalar_sql_positions() {
    for statement in [
        "SELECT name FROM cities WHERE geometry='x'",
        "SELECT name FROM cities ORDER BY geometry",
        "SELECT geometry||'x' FROM cities",
        "SELECT NOT geometry FROM cities",
        "SELECT -geometry FROM cities",
        "SELECT name FROM cities WHERE geometry",
        "SELECT geometry AND TRUE FROM cities",
        "SELECT geometry LIKE '%' FROM cities",
        "SELECT name LIKE geometry FROM cities",
        "SELECT pop IN (geometry) FROM cities",
        "SELECT geometry IN (1) FROM cities",
        "SELECT pop BETWEEN geometry AND 2 FROM cities",
        "SELECT ST_Buffer(geometry,geometry) FROM cities",
    ] {
        let error = query(&data(), statement).expect_err(statement);
        assert!(error.to_string().contains("geometry"), "{statement}: {error}");
    }
    let layers = data();
    assert!(terrio::ops::sql::Expression::parse("geometry").unwrap().bind(&layers[0].schema).is_err());
    let out = query(&layers, "SELECT geometry IS NULL AS missing FROM cities LIMIT 1").unwrap();
    assert_eq!(out.features[0].attributes, vec![V::Integer(0)]);
}

#[test]
fn untransformed_geometry_projections_preserve_the_source_crs() {
    let mut layers = data();
    let crs = terrio::vector::Crs { epsg: Some(99_999_999), wkt: Some("custom source WKT".into()) };
    layers[0].crs = Some(crs.clone());
    let statements: &[&str] = &[
        "SELECT geometry FROM cities LIMIT 1",
        #[cfg(feature = "vector-ops")]
        "SELECT ST_Centroid(geometry) FROM cities LIMIT 1",
        #[cfg(feature = "vector-ops")]
        "SELECT ST_Buffer(geometry,1) FROM cities LIMIT 1",
    ];
    for &statement in statements {
        let out = query(&layers, statement).unwrap();
        assert_eq!(out.crs.as_ref().unwrap().epsg, crs.epsg);
        assert_eq!(out.crs.as_ref().unwrap().wkt, crs.wkt);
    }
}

#[cfg(feature = "vector-ops")]
#[test]
fn geometry_projections_use_joined_attribute_arguments() {
    let mut layers = data();
    layers[1].schema.add_field(FieldDef::new("distance", FieldType::Float));
    for feature in &mut layers[1].features {
        feature.attributes.push(V::Float(1.25));
    }
    let out =
        query(&layers, "SELECT name,ST_Buffer(c.geometry,n.distance) AS shape FROM cities c LEFT JOIN nations n ON c.key=n.id").unwrap();
    assert!(out.features[..2].iter().all(|f| f.geometry.is_some()));
    assert!(out.features[2..].iter().all(|f| f.geometry.is_none()));
    let coordinates = out.features[0].geometry.as_ref().unwrap().all_coords();
    let min_x = coordinates.iter().map(|c| c.x).fold(f64::INFINITY, f64::min);
    let max_x = coordinates.iter().map(|c| c.x).fold(f64::NEG_INFINITY, f64::max);
    assert!((min_x + 1.25).abs() < 1e-10 && (max_x - 1.25).abs() < 1e-10);
}

#[test]
fn grouped_order_accepts_primary_table_qualifiers() {
    let out = query(&data(), "SELECT key,COUNT(*) AS n FROM cities c GROUP BY c.key ORDER BY c.key DESC").unwrap();
    assert_eq!(out.features.iter().map(|f| f.attributes[0].clone()).collect::<Vec<_>>(), vec![V::Integer(2), V::Integer(1), V::Null]);
    assert!(query(&data(), "SELECT key,COUNT(*) AS n FROM cities c GROUP BY c.key ORDER BY missing.key").is_err());
}

#[test]
fn standalone_filters_reject_spatial_functions_without_select_context() {
    for filter in ["ST_Transform(geometry,3857) IS NULL", "ST_Area(geometry)>0", "ST_Intersects(geometry,NULL)", "1+ST_Length(NULL)>0"] {
        let layers = data();
        let error = terrio::ops::sql::Expression::parse(filter).unwrap().bind(&layers[0].schema).expect_err(filter);
        assert!(error.to_string().contains("SELECT"), "{error}");
    }
    let layers = data();
    #[cfg(feature = "vector-ops")]
    assert_eq!(
        query(&layers, "SELECT name FROM cities WHERE ST_Intersects(ST_Transform(geometry,3857),ST_Transform(geometry,3857))=1")
            .unwrap()
            .features
            .len(),
        4
    );
    let parsed_select = terrio::ops::sql::Select::parse("SELECT name FROM cities WHERE ST_Area(NULL)>0").unwrap();
    assert!(parsed_select.filter.unwrap().bind(&layers[0].schema).unwrap_err().to_string().contains("SELECT"));
    assert!(terrio::ops::sql::Expression::parse("geometry IS NULL").unwrap().bind(&layers[0].schema).is_err());
    let mut attributes = Layer::new("attributes");
    attributes.schema.add_field(FieldDef::new("geometry", FieldType::Integer));
    let row = Feature { fid: 0, geometry: None, attributes: vec![V::Integer(1)] };
    assert!(terrio::ops::sql::Expression::parse("geometry=1").unwrap().bind(&attributes.schema).unwrap().matches(&row));
    for statement in [
        "SELECT DISTINCT geometry FROM cities",
        "SELECT COUNT(DISTINCT geometry) FROM cities",
        "SELECT COUNT(*) FROM cities GROUP BY geometry",
    ] {
        assert!(query(&layers, statement).is_err(), "{statement}");
    }
}

#[test]
fn duplicate_output_names_are_rejected_before_query_or_conversion_execution() {
    let layers = data();
    for statement in [
        "SELECT name,pop AS name FROM cities",
        "SELECT name,pop*2 AS name FROM cities WHERE pop<0",
        "SELECT key AS n,COUNT(*) AS n FROM cities GROUP BY key",
        "SELECT key AS n,COUNT(*) AS N FROM cities GROUP BY key",
        "SELECT COUNT(*) AS n,SUM(pop) AS n FROM cities",
        "SELECT *,pop AS name FROM cities",
    ] {
        let standalone = query(&layers, statement).expect_err(statement);
        assert!(standalone.to_string().contains("duplicate output field"), "{standalone}");
        let options = terrio::ops::vector_filter::VectorTranslateOptions { sql: Some(statement.into()), ..Default::default() };
        let translated = terrio::ops::vector_filter::translate(&layers, &options).expect_err(statement);
        assert!(translated.to_string().contains("duplicate output field"), "{translated}");
    }
}

#[test]
fn qualified_group_order_uses_source_field_before_colliding_aggregate_alias() {
    let layers = data();
    let qualified = query(&layers, "SELECT key AS k,COUNT(*) AS key FROM cities c GROUP BY c.key ORDER BY c.key DESC LIMIT 1").unwrap();
    assert_eq!(qualified.features[0].attributes, vec![V::Integer(2), V::Integer(1)]);
    let alias = query(&layers, "SELECT key AS k,COUNT(*) AS key FROM cities c GROUP BY c.key ORDER BY key DESC LIMIT 1").unwrap();
    assert_eq!(alias.features[0].attributes, vec![V::Integer(1), V::Integer(2)]);
}

#[cfg(feature = "vector-ops")]
#[test]
fn buffers_declare_multipolygon_for_null_and_singlepart_results_without_crs() {
    let mut source = Layer::new("shapes");
    source.geom_type = Some(terrio::vector::GeometryType::Point);
    source.features.push(Feature { fid: 1, geometry: None, attributes: vec![] });
    for geometry in [None, Some(Geometry::Point(Coord::xy(0., 0.)))] {
        source.features[0].geometry = geometry.clone();
        let out = query(std::slice::from_ref(&source), "SELECT ST_Buffer(geometry,1) AS shape FROM shapes").unwrap();
        assert_eq!(out.geom_type, Some(terrio::vector::GeometryType::MultiPolygon));
        if geometry.is_none() {
            assert!(out.features[0].geometry.is_none());
        } else {
            assert!(matches!(&out.features[0].geometry,Some(Geometry::MultiPolygon(parts)) if parts.len()==1));
        }
        #[cfg(feature = "sqlite")]
        {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("buffer.gpkg");
            terrio::write_vector(&[out], path.to_str().unwrap(), &Default::default()).unwrap();
            let read = terrio::open_vector(path.to_str().unwrap(), &Default::default()).unwrap();
            assert_eq!(read.layers[0].geom_type, Some(terrio::vector::GeometryType::MultiPolygon));
            assert_eq!(read.layers[0].features[0].geometry.is_none(), geometry.is_none());
        }
    }
}
