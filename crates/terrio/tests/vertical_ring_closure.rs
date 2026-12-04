//! Regression tests for 3D rings whose closing edge is vertical (`first.xy == last.xy`,
//! `first.z != last.z`), verifying both raw stored geometries and readback across drivers.
//!
//! Reference: GDAL 3.13.3 (`OGRLinearRing::closeRings`) compares X, Y and Z when determining
//! whether a ring is closed, while allowing distinct M values on an explicitly closed ring.

use std::fs;
#[cfg(feature = "parquet")]
use terrio::arrow::{ArrowWriteOptions, CoordinateLayout, GeometryEncoding, layer_from_arrow, layer_to_arrow};
use terrio::formats::VectorDriver;
use terrio::memory::{open_bytes, parse_geometries};
use terrio::ops::geometry::vertices;
use terrio::ops::simplify::segmentize;
#[cfg(all(feature = "sqlite", feature = "flatgeobuf"))]
use terrio::stream::FeatureWriter;
#[cfg(all(feature = "sqlite", feature = "flatgeobuf"))]
use terrio::vector::cursor::{FeatureCursor, GeometryRead};
use terrio::vector::{Coord, Ring};
use terrio::{Dataset, Feature, FieldDef, FieldType, FieldValue, Geometry, Layer, VectorWriteOptions};

fn vertical_ring_open() -> Vec<Coord> {
    vec![Coord::xyz(0.0, 0.0, 1.0), Coord::xyz(1.0, 1.0, 1.0), Coord::xyz(0.0, 0.0, 0.0)]
}

fn vertical_ring_closed() -> Vec<Coord> {
    vec![Coord::xyz(0.0, 0.0, 1.0), Coord::xyz(1.0, 1.0, 1.0), Coord::xyz(0.0, 0.0, 0.0), Coord::xyz(0.0, 0.0, 1.0)]
}

fn vertical_hole_open() -> Vec<Coord> {
    vec![Coord::xyz(0.2, 0.2, 0.8), Coord::xyz(0.8, 0.8, 0.8), Coord::xyz(0.2, 0.2, 0.2)]
}

fn vertical_hole_closed() -> Vec<Coord> {
    vec![Coord::xyz(0.2, 0.2, 0.8), Coord::xyz(0.8, 0.8, 0.8), Coord::xyz(0.2, 0.2, 0.2), Coord::xyz(0.2, 0.2, 0.8)]
}

fn vertical_polygon_layer(multipolygon: bool) -> Layer {
    let mut layer = Layer::new("vertical").with_epsg(3011);
    layer.add_field(FieldDef::new("id", FieldType::Integer));
    let geometry = if multipolygon {
        Geometry::multi_polygon(vec![(vertical_ring_open(), vec![vertical_hole_open()])])
    } else {
        Geometry::polygon(vertical_ring_open(), vec![vertical_hole_open()])
    };
    layer.push(Feature { fid: 1, geometry: Some(geometry), attributes: vec![FieldValue::Integer(1)] });
    layer
}

fn open_vector_bytes(bytes: &[u8], name: &str) -> Layer {
    match open_bytes(bytes.to_vec(), name).unwrap() {
        Dataset::Vector(mut v) => v.layers.remove(0),
        Dataset::Raster(_) => panic!("expected vector dataset for {name}"),
    }
}

#[cfg(all(feature = "sqlite", feature = "flatgeobuf"))]
fn assert_cursor_exact_rings(path: &std::path::Path, multipolygon: bool) {
    let mut cursor = FeatureCursor::open(path, None, Default::default()).unwrap();
    let batch = cursor.read_batch(16, GeometryRead::Decode).unwrap().unwrap();
    assert_eq!(batch.features.len(), 1);
    let expected_ext = vertical_ring_closed();
    let expected_hole = vertical_hole_closed();
    match batch.features[0].geometry.as_ref().unwrap() {
        Geometry::Polygon { exterior, interiors } if !multipolygon => {
            assert_eq!(exterior.0, expected_ext, "stored exterior ring in {}", path.display());
            assert_eq!(interiors, &[Ring::new(expected_hole)], "stored hole ring in {}", path.display());
        }
        Geometry::MultiPolygon(parts) if multipolygon => {
            assert_eq!(parts.len(), 1);
            assert_eq!(parts[0].0.0, expected_ext, "stored exterior ring in {}", path.display());
            assert_eq!(parts[0].1, vec![Ring::new(expected_hole)], "stored hole ring in {}", path.display());
        }
        other => panic!("unexpected stored geometry in {}: {other:?}", path.display()),
    }
}

fn assert_open_vector_round_trip(path: &std::path::Path, multipolygon: bool) {
    let ds = terrio::open_vector(path.to_str().unwrap(), &Default::default()).unwrap();
    let geom = ds.layers[0].features[0].geometry.as_ref().unwrap();
    let expected_ext = vertical_ring_open();
    let expected_hole = vertical_hole_open();
    match geom {
        Geometry::Polygon { exterior, interiors } if !multipolygon => {
            assert_eq!(exterior.0, expected_ext, "readback exterior ring in {}", path.display());
            assert_eq!(interiors, &[Ring::new(expected_hole)], "readback hole ring in {}", path.display());
        }
        Geometry::MultiPolygon(parts) if multipolygon => {
            assert_eq!(parts.len(), 1);
            assert_eq!(parts[0].0.0, expected_ext, "readback exterior ring in {}", path.display());
            assert_eq!(parts[0].1, vec![Ring::new(expected_hole)], "readback hole ring in {}", path.display());
        }
        other => panic!("unexpected readback geometry in {}: {other:?}", path.display()),
    }
}

#[cfg(all(feature = "sqlite", feature = "flatgeobuf"))]
#[test]
fn geopackage_and_flatgeobuf_store_closed_vertical_rings() {
    let dir = tempfile::tempdir().unwrap();
    for multipolygon in [false, true] {
        let layer = vertical_polygon_layer(multipolygon);
        let tag = if multipolygon { "multi" } else { "poly" };
        for (ext, driver) in [("gpkg", VectorDriver::GPKG), ("fgb", VectorDriver::FlatGeobuf)] {
            let whole = dir.path().join(format!("{tag}_whole.{ext}"));
            let opts = VectorWriteOptions { driver: Some(driver), ..Default::default() };
            terrio::write_vector(std::slice::from_ref(&layer), whole.to_str().unwrap(), &opts).unwrap();
            assert_cursor_exact_rings(&whole, multipolygon);
            assert_open_vector_round_trip(&whole, multipolygon);

            let streamed = dir.path().join(format!("{tag}_stream.{ext}"));
            let mut writer = FeatureWriter::create(streamed.to_str().unwrap(), &layer, None, &Default::default()).unwrap();
            writer.write(&layer).unwrap();
            writer.finish().unwrap();
            assert_cursor_exact_rings(&streamed, multipolygon);
            assert_open_vector_round_trip(&streamed, multipolygon);
        }
    }
}

/// An input ring `[A, B, C, A']` whose last vertex shares XY with `A` but differs in Z is unclosed
/// in 3D (as GDAL 3.13.3 reports): writing closes it once to `[A, B, C, A', A]` (5 vertices), and
/// subsequent read/write round-trips stabilize at 5 vertices without growing.
#[cfg(all(feature = "sqlite", feature = "flatgeobuf"))]
#[test]
fn four_vertex_vertical_closing_edge_stabilizes_at_five_vertices_across_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let a = Coord::xyz(0.0, 0.0, 1.0);
    let b = Coord::xyz(2.0, 0.0, 2.0);
    let c = Coord::xyz(0.0, 2.0, 3.0);
    let a_prime = Coord::xyz(0.0, 0.0, 9.0);
    let open_quad = vec![a.clone(), b.clone(), c.clone(), a_prime.clone()];
    let closed_quad = vec![a.clone(), b, c, a_prime, a];

    let mut layer = Layer::new("quad").with_epsg(3011);
    layer.push(Feature { fid: 1, geometry: Some(Geometry::polygon(open_quad.clone(), vec![])), attributes: vec![] });

    for (ext, driver) in [("gpkg", VectorDriver::GPKG), ("fgb", VectorDriver::FlatGeobuf)] {
        let p1 = dir.path().join(format!("pass1.{ext}"));
        let p2 = dir.path().join(format!("pass2.{ext}"));
        let opts = VectorWriteOptions { driver: Some(driver), ..Default::default() };
        terrio::write_vector(std::slice::from_ref(&layer), p1.to_str().unwrap(), &opts).unwrap();
        let reopened1 = terrio::open_vector(p1.to_str().unwrap(), &Default::default()).unwrap();
        assert_eq!(reopened1.layers[0].features[0].geometry, Some(Geometry::polygon(open_quad.clone(), vec![])));

        terrio::write_vector(&reopened1.layers, p2.to_str().unwrap(), &opts).unwrap();
        for p in [&p1, &p2] {
            let mut cursor = FeatureCursor::open(p, None, Default::default()).unwrap();
            let batch = cursor.read_batch(8, GeometryRead::Decode).unwrap().unwrap();
            assert_eq!(batch.features[0].geometry, Some(Geometry::polygon(closed_quad.clone(), vec![])), "{}", p.display());
        }
    }
}

#[test]
fn geojson_wkt_csv_gml_kml_store_closed_vertical_rings_and_keep_unclosed_corner() {
    let dir = tempfile::tempdir().unwrap();
    let expected_json = serde_json::json!([[0.0, 0.0, 1.0], [1.0, 1.0, 1.0], [0.0, 0.0, 0.0], [0.0, 0.0, 1.0]]);
    let expected_hole_json = serde_json::json!([[0.2, 0.2, 0.8], [0.8, 0.8, 0.8], [0.2, 0.2, 0.2], [0.2, 0.2, 0.8]]);

    // GeoJSON (default and RFC 7946)
    for multipolygon in [false, true] {
        let layer = vertical_polygon_layer(multipolygon);
        let tag = if multipolygon { "multi" } else { "poly" };
        let path = dir.path().join(format!("{tag}.geojson"));
        terrio::write_vector(
            std::slice::from_ref(&layer),
            path.to_str().unwrap(),
            &VectorWriteOptions { driver: Some(VectorDriver::GeoJSON), ..Default::default() },
        )
        .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let doc: serde_json::Value = serde_json::from_str(&text).unwrap();
        let rings =
            if multipolygon { &doc["features"][0]["geometry"]["coordinates"][0] } else { &doc["features"][0]["geometry"]["coordinates"] };
        assert_eq!(rings[0], expected_json);
        assert_eq!(rings[1], expected_hole_json);
        assert_open_vector_round_trip(&path, multipolygon);

        let rfc_path = dir.path().join(format!("{tag}_rfc.geojson"));
        let mut rfc_opts = VectorWriteOptions { driver: Some(VectorDriver::GeoJSON), ..Default::default() };
        rfc_opts.geojson.set("RFC7946", "YES").unwrap();
        terrio::write_vector(std::slice::from_ref(&layer), rfc_path.to_str().unwrap(), &rfc_opts).unwrap();
        let rfc_doc: serde_json::Value = serde_json::from_str(&fs::read_to_string(&rfc_path).unwrap()).unwrap();
        let rfc_rings = if multipolygon {
            &rfc_doc["features"][0]["geometry"]["coordinates"][0]
        } else {
            &rfc_doc["features"][0]["geometry"]["coordinates"]
        };
        let ext = rfc_rings[0].as_array().unwrap();
        assert_eq!(ext.len(), 4);
        assert_eq!(ext.first(), ext.last());
    }

    // Unclosed vertical GeoJSON ring must keep C.
    let unclosed_geojson =
        br#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{},"geometry":{"type":"Polygon","coordinates":[[[0,0,1],[1,1,1],[0,0,0]]]}}]}"#;
    let parsed_unclosed = open_vector_bytes(unclosed_geojson, "unclosed.geojson");
    assert_eq!(parsed_unclosed.features[0].geometry, Some(Geometry::polygon(vertical_ring_open(), vec![])));

    // WKT & CSV (AS_WKT)
    let poly = Geometry::polygon(vertical_ring_open(), vec![]);
    assert_eq!(parse_geometries("POLYGON Z ((0 0 1,1 1 1,0 0 0))", "u").unwrap().features[0].geometry, Some(poly.clone()));

    let csv_path = dir.path().join("vertical.csv");
    let mut csv_layer = Layer::new("vertical").with_epsg(4326);
    csv_layer.push(Feature { fid: 1, geometry: Some(poly.clone()), attributes: vec![] });
    let mut csv_opts = VectorWriteOptions { driver: Some(VectorDriver::CSV), ..Default::default() };
    csv_opts.csv.set("GEOMETRY", "AS_WKT").unwrap();
    terrio::write_vector(std::slice::from_ref(&csv_layer), csv_path.to_str().unwrap(), &csv_opts).unwrap();
    let csv_text = fs::read_to_string(&csv_path).unwrap();
    assert!(csv_text.contains("POLYGON Z ((0 0 1,1 1 1,0 0 0,0 0 1))"), "{csv_text}");
    let csv_back = terrio::open_vector(csv_path.to_str().unwrap(), &Default::default()).unwrap();
    assert_eq!(csv_back.layers[0].features[0].geometry, Some(poly.clone()));

    // GML
    let gml_path = dir.path().join("vertical.gml");
    terrio::write_vector(
        std::slice::from_ref(&csv_layer),
        gml_path.to_str().unwrap(),
        &VectorWriteOptions { driver: Some(VectorDriver::GML), ..Default::default() },
    )
    .unwrap();
    let gml_text = fs::read_to_string(&gml_path).unwrap();
    assert!(gml_text.contains("0 0 1 1 1 1 0 0 0 0 0 1"), "{gml_text}");
    let gml_back = terrio::open_vector(gml_path.to_str().unwrap(), &Default::default()).unwrap();
    assert_eq!(gml_back.layers[0].features[0].geometry, Some(poly.clone()));
    let unclosed_gml = br#"<ogr:FeatureCollection xmlns:ogr="o" xmlns:gml="http://www.opengis.net/gml"><ogr:featureMember><ogr:t gml:id="t.0"><ogr:geometryProperty><gml:Polygon srsName="urn:ogc:def:crs:EPSG::4326"><gml:exterior><gml:LinearRing><gml:posList srsDimension="3">0 0 1 1 1 1 0 0 0</gml:posList></gml:LinearRing></gml:exterior></gml:Polygon></ogr:geometryProperty></ogr:t></ogr:featureMember></ogr:FeatureCollection>"#;
    assert_eq!(open_vector_bytes(unclosed_gml, "unclosed.gml").features[0].geometry, Some(poly.clone()));

    // KML
    let kml_path = dir.path().join("vertical.kml");
    terrio::write_vector(
        std::slice::from_ref(&csv_layer),
        kml_path.to_str().unwrap(),
        &VectorWriteOptions { driver: Some(VectorDriver::KML), ..Default::default() },
    )
    .unwrap();
    let kml_text = fs::read_to_string(&kml_path).unwrap();
    assert!(kml_text.contains("<coordinates>0,0,1 1,1,1 0,0,0 0,0,1</coordinates>"), "{kml_text}");
    let kml_back = terrio::open_vector(kml_path.to_str().unwrap(), &Default::default()).unwrap();
    assert_eq!(kml_back.layers[0].features[0].geometry, Some(poly.clone()));
    let unclosed_kml = br#"<kml><Document><Placemark><Polygon><outerBoundaryIs><LinearRing><coordinates>0,0,1 1,1,1 0,0,0</coordinates></LinearRing></outerBoundaryIs></Polygon></Placemark></Document></kml>"#;
    assert_eq!(open_vector_bytes(unclosed_kml, "unclosed.kml").features[0].geometry, Some(poly.clone()));

    // TopoJSON reader: an unclosed 3D arc must keep C.
    let unclosed_topo = br#"{"type":"Topology","objects":{"t":{"type":"GeometryCollection","geometries":[{"type":"Polygon","arcs":[[0]]}]}},"arcs":[[[0,0,1],[1,1,1],[0,0,0]]]}"#;
    assert_eq!(open_vector_bytes(unclosed_topo, "unclosed.topojson").features[0].geometry, Some(poly));
}

#[test]
fn shapefile_stores_closed_vertical_ring_with_four_vertices() {
    let dir = tempfile::tempdir().unwrap();
    let shp_path = dir.path().join("vertical.shp");
    let mut layer = Layer::new("vertical").with_epsg(3011);
    layer.push(Feature { fid: 1, geometry: Some(Geometry::polygon(vertical_ring_open(), vec![])), attributes: vec![] });
    terrio::write_vector(
        &[layer],
        shp_path.to_str().unwrap(),
        &VectorWriteOptions { driver: Some(VectorDriver::Shapefile), ..Default::default() },
    )
    .unwrap();

    // Parse raw .shp record: 100-byte file header + 8-byte record header + shape payload.
    // PolygonZ payload: type(4) + box(32) + num_parts(4) + num_points(4) + parts(4*1) + xy(16*4) + zrange(16) + z(8*4).
    let shp = fs::read(&shp_path).unwrap();
    let rec = &shp[108..];
    let shape_type = i32::from_le_bytes(rec[0..4].try_into().unwrap());
    let num_parts = i32::from_le_bytes(rec[36..40].try_into().unwrap());
    let num_points = i32::from_le_bytes(rec[40..44].try_into().unwrap());
    assert_eq!((shape_type, num_parts, num_points), (15, 1, 4));
    let xy_start = 48;
    let z_start = xy_start + 4 * 16 + 16;
    let pts: Vec<(f64, f64, f64)> = (0..4)
        .map(|i| {
            let x = f64::from_le_bytes(rec[xy_start + 16 * i..xy_start + 16 * i + 8].try_into().unwrap());
            let y = f64::from_le_bytes(rec[xy_start + 16 * i + 8..xy_start + 16 * i + 16].try_into().unwrap());
            let z = f64::from_le_bytes(rec[z_start + 8 * i..z_start + 8 * i + 8].try_into().unwrap());
            (x, y, z)
        })
        .collect();
    assert_eq!(pts.first(), pts.last(), "raw .shp PolygonZ ring must be closed: {pts:?}");
    assert!(pts.contains(&(0.0, 0.0, 1.0)) && pts.contains(&(1.0, 1.0, 1.0)) && pts.contains(&(0.0, 0.0, 0.0)), "{pts:?}");

    let back = terrio::open_vector(shp_path.to_str().unwrap(), &Default::default()).unwrap();
    let Some(Geometry::Polygon { exterior, .. }) = &back.layers[0].features[0].geometry else { panic!("not a polygon") };
    assert_eq!(exterior.0.len(), 3);
    assert!(exterior.0.contains(&Coord::xyz(0.0, 0.0, 1.0)));
    assert!(exterior.0.contains(&Coord::xyz(1.0, 1.0, 1.0)));
    assert!(exterior.0.contains(&Coord::xyz(0.0, 0.0, 0.0)));
}

#[test]
fn geometry_ops_preserve_vertical_ring_closure() {
    let layer = vertical_polygon_layer(false);

    // ops::geometry::vertices emits all 4 closed vertices per ring.
    let pts_layer = vertices(&layer);
    let ring_col = pts_layer.schema.fields().iter().position(|f| f.name == "ring_index").unwrap();
    let ext_pts: Vec<_> = pts_layer
        .features
        .iter()
        .filter(|f| f.attributes[ring_col] == FieldValue::Integer(0))
        .map(|f| match f.geometry.as_ref().unwrap() {
            Geometry::Point(c) => c.clone(),
            other => panic!("expected point, got {other:?}"),
        })
        .collect();
    assert_eq!(ext_pts, vertical_ring_closed());
    let hole_pts: Vec<_> = pts_layer
        .features
        .iter()
        .filter(|f| f.attributes[ring_col] == FieldValue::Integer(1))
        .map(|f| match f.geometry.as_ref().unwrap() {
            Geometry::Point(c) => c.clone(),
            other => panic!("expected point, got {other:?}"),
        })
        .collect();
    assert_eq!(hole_pts, vertical_hole_closed());

    // ops::simplify::segmentize keeps all three corners of the vertical triangle.
    let seg = segmentize(layer.features[0].geometry.as_ref().unwrap(), 10.0).unwrap();
    assert_eq!(seg, layer.features[0].geometry.clone().unwrap());
}

#[cfg(feature = "parquet")]
#[test]
fn geoparquet_and_geoarrow_preserve_vertical_ring_closure() {
    let dir = tempfile::tempdir().unwrap();
    let layer = vertical_polygon_layer(false);

    // GeoParquet WKB round-trip
    let pq_path = dir.path().join("vertical.parquet");
    terrio::write_vector(
        std::slice::from_ref(&layer),
        pq_path.to_str().unwrap(),
        &VectorWriteOptions { driver: Some(VectorDriver::Parquet), ..Default::default() },
    )
    .unwrap();
    assert_open_vector_round_trip(&pq_path, false);

    // GeoArrow (both separated and interleaved)
    for layout in [CoordinateLayout::Separated, CoordinateLayout::Interleaved] {
        let opts = ArrowWriteOptions { geometry_encoding: GeometryEncoding::GeoArrow, coordinates: layout, ..Default::default() };
        let table = layer_to_arrow(&layer, &opts).unwrap();
        let geom_col = table.batches[0].column_by_name("geometry").unwrap();
        let poly_arr = geom_col.as_any().downcast_ref::<arrow_array::ListArray>().unwrap();
        let rings = poly_arr.value(0);
        let ring_list = rings.as_any().downcast_ref::<arrow_array::ListArray>().unwrap();
        assert_eq!(ring_list.value(0).len(), 4, "GeoArrow exterior ring must store 4 closed vertices ({layout:?})");
        assert_eq!(ring_list.value(1).len(), 4, "GeoArrow hole ring must store 4 closed vertices ({layout:?})");

        let back = layer_from_arrow(&table.schema, &table.batches, "vertical").unwrap();
        assert_eq!(back.features[0].geometry, layer.features[0].geometry);
    }
}

#[cfg(all(feature = "sqlite", feature = "flatgeobuf"))]
#[test]
fn measured_rings_with_matching_xyz_keep_distinct_closing_m() {
    use terrio::stream::{FlatGeobufIndex, FlatGeobufWriteOptions};
    use terrio::vector::schema::{DeclaredGeometry, DeclaredSchema, Dimension};

    let dir = tempfile::tempdir().unwrap();
    let zm = |x, y, z, m| Coord { x, y, z: Some(z), m: Some(m) };
    let ring = vec![zm(0.0, 0.0, 1.0, 0.0), zm(2.0, 0.0, 2.0, 2.0), zm(0.0, 2.0, 3.0, 4.0), zm(0.0, 0.0, 1.0, 6.0)];
    let mut layer = Layer::new("measured").with_epsg(3011);
    layer.push(Feature { fid: 1, geometry: Some(Geometry::polygon(ring.clone(), vec![])), attributes: vec![] });

    let gpkg_path = dir.path().join("measured.gpkg");
    terrio::write_vector(
        std::slice::from_ref(&layer),
        gpkg_path.to_str().unwrap(),
        &VectorWriteOptions { driver: Some(VectorDriver::GPKG), ..Default::default() },
    )
    .unwrap();

    let fgb_path = dir.path().join("measured.fgb");
    let schema = DeclaredSchema {
        name: Some("measured".into()),
        geometry: Some(DeclaredGeometry {
            kind: Some(terrio::GeometryType::Polygon),
            z: Dimension::Required,
            m: Dimension::Required,
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut writer = FeatureWriter::create_flatgeobuf(
        fgb_path.to_str().unwrap(),
        &schema,
        &FlatGeobufWriteOptions { index: FlatGeobufIndex::Disabled, ..Default::default() },
    )
    .unwrap();
    writer.write_features(&layer.features).unwrap();
    writer.finish().unwrap();

    for path in [gpkg_path, fgb_path] {
        let mut cursor = FeatureCursor::open(&path, None, Default::default()).unwrap();
        let batch = cursor.read_batch(8, GeometryRead::Decode).unwrap().unwrap();
        assert_eq!(batch.features[0].geometry, Some(Geometry::polygon(ring.clone(), vec![])), "{}", path.display());
        let reopened = terrio::open_vector(path.to_str().unwrap(), &Default::default()).unwrap();
        assert_eq!(reopened.layers[0].features[0].geometry, Some(Geometry::polygon(ring.clone(), vec![])), "{}", path.display());
    }
}
