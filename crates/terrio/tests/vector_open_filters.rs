// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! `open_vector` applies the spatial filter, then `skip_features`, then `max_features`, whatever
//! the driver: GeoJSON, FlatGeobuf, Shapefile, GeoPackage and GML (read whole) give the same features. Written to
//! match `OGRLayer::SetSpatialFilterRect` of GDAL 3.13.3: a feature is kept when its geometry's
//! envelope intersects the rectangle, boundary included, and one without a geometry is dropped.

use terrio::vector::{Coord, Feature, FieldDef, FieldType, FieldValue, Geometry, GeometryType, Layer};
use terrio::{VectorOpenOptions, VectorWriteOptions};

/// Lines `[i, i + 0.5]` at `y = 0` for ids 0..=5, a feature without geometry (id 9) after id 2,
/// and a long line (id 6) that crosses the test rectangle with no vertex inside it.
fn fixture() -> Layer {
    let mut layer = Layer::new("lines").with_geom_type(GeometryType::LineString);
    layer.add_field(FieldDef::new("id", FieldType::Integer));
    let line = |a: f64, b: f64| Geometry::LineString(vec![Coord::xy(a, 0.0), Coord::xy(b, 0.0)]);
    let rows = [
        (0, Some(line(0.0, 0.5))),
        (1, Some(line(1.0, 1.5))),
        (2, Some(line(2.0, 2.5))),
        (9, None),
        (3, Some(line(3.0, 3.5))),
        (4, Some(line(4.0, 4.5))),
        (5, Some(line(5.0, 5.5))),
        (6, Some(line(-10.0, 10.0))),
    ];
    for (i, (id, geometry)) in rows.into_iter().enumerate() {
        let mut f = Feature::new();
        f.fid = i as u64;
        f.geometry = geometry;
        f.attributes = vec![FieldValue::Integer(id)];
        layer.features.push(f);
    }
    layer
}

fn ids(path: &str, options: &VectorOpenOptions) -> Vec<i64> {
    let ds = terrio::open_vector(path, options).unwrap();
    // GML adds a `gml_id` field before the fixture's `id`.
    let layer = &ds.layers[0];
    let column = layer.schema.field_index("id").expect("an id field");
    layer
        .features
        .iter()
        .map(|f| match f.attributes[column] {
            FieldValue::Integer(i) => i,
            ref other => panic!("id is {other:?}"),
        })
        .collect()
}

#[test]
fn every_driver_filters_then_skips_then_limits() {
    let dir = tempfile::tempdir().unwrap();
    let rect = (1.2, -1.0, 3.2, 1.0);
    let with = |spatial_filter, skip_features, max_features| VectorOpenOptions {
        spatial_filter,
        skip_features,
        max_features,
        ..Default::default()
    };
    let cases: Vec<(&str, VectorOpenOptions, Vec<i64>)> = vec![
        ("filter", with(Some(rect), 0, None), vec![1, 2, 3, 6]),
        ("filter, skip 1", with(Some(rect), 1, None), vec![2, 3, 6]),
        ("filter, max 2", with(Some(rect), 0, Some(2)), vec![1, 2]),
        ("filter, skip 1, max 2", with(Some(rect), 1, Some(2)), vec![2, 3]),
        ("filter, max 0", with(Some(rect), 0, Some(0)), vec![]),
        ("inverted corners", with(Some((3.2, 1.0, 1.2, -1.0)), 0, None), vec![1, 2, 3, 6]),
        ("skip 2, max 3", with(None, 2, Some(3)), vec![2, 9, 3]),
    ];
    let mut wrong = Vec::new();
    for name in ["lines.geojson", "lines.fgb", "lines.shp", "lines.gpkg", "lines.gml"] {
        let path = dir.path().join(name);
        let path = path.to_str().unwrap();
        terrio::write_vector(&[fixture()], path, &VectorWriteOptions::default()).unwrap();
        for (case, options, expected) in &cases {
            let got = ids(path, options);
            if &got != expected {
                wrong.push(format!("{name}: {case}: got {got:?}, expected {expected:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// GDAL refuses a spatial filter on a layer without a geometry field ("Cannot set spatial filter:
/// no geometry field present in layer"), so its rows are all read: a CSV without coordinates keeps
/// every row.
#[test]
fn layer_without_geometry_ignores_the_spatial_filter() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rows.csv");
    std::fs::write(&path, "id,name\n1,a\n2,b\n3,c\n").unwrap();
    let options = VectorOpenOptions { spatial_filter: Some((0.0, 0.0, 1.0, 1.0)), max_features: Some(2), ..Default::default() };
    let ds = terrio::open_vector(path.to_str().unwrap(), &options).unwrap();
    assert_eq!(ds.layers[0].features.len(), 2);
}

/// A GeoJSON layer whose features all have a null geometry still has a geometry field, so a spatial
/// filter drops every feature, as `ogrinfo -spat` does with GDAL 3.11.4.
#[test]
fn layer_of_null_geometries_is_emptied_by_the_spatial_filter() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nulls.geojson");
    let features = r#"[{"type":"Feature","properties":{"id":1},"geometry":null},{"type":"Feature","properties":{"id":2},"geometry":null}]"#;
    std::fs::write(&path, format!(r#"{{"type":"FeatureCollection","features":{features}}}"#)).unwrap();
    let options = VectorOpenOptions { spatial_filter: Some((0.0, 0.0, 1.0, 1.0)), ..Default::default() };
    let ds = terrio::open_vector(path.to_str().unwrap(), &options).unwrap();
    assert_eq!(ds.layers[0].features.len(), 0);
}
